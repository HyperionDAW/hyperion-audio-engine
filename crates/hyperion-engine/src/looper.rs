//! Live looper: record-to-loop on a track, locked to the transport.
//!
//! A looper records a track's input for a number of bars, then plays the loop back into the
//! track, in front of its inserts. Audio tracks loop the device input; instrument tracks loop
//! their incoming live MIDI. An overdub adds one layer on top (up to [`LOOPER_LAYERS`]); undo
//! and redo step through the layers. The engine has [`LOOPERS`] loopers, one per track.
//!
//! * Control thread: [`EngineHandle::looper_arm`](crate::EngineHandle::looper_arm) arms a loop,
//!   [`EngineHandle::looper_request`](crate::EngineHandle::looper_request) sends
//!   [`LooperRequest`]s, [`LooperView`] shows what every looper does, and
//!   [`EngineHandle::looper_audio`](crate::EngineHandle::looper_audio) /
//!   [`EngineHandle::looper_notes`](crate::EngineHandle::looper_notes) read a finished loop.
//! * Audio thread: the loopers run once per transport segment. They allocate nothing and
//!   take no lock.
//!
//! Timing: recording starts on the next bar line once the transport
//! rolls, lasts the armed number of bars and then plays. The loop length in frames is fixed
//! when the loop is armed, from the tempo given then: recording starts, and layers are
//! written, only while the transport runs at that tempo. At another tempo the loop still
//! follows the beat (it is read faster or slower, with linear interpolation), so it is
//! re-pitched rather than stretched. Bar lines are counted from beat 0 in the armed bar
//! length.
//!
//! Memory: every layer is allocated on the control thread, its pages touched there. The audio
//! thread owns a layer alone while it writes it; a finished layer is handed to the control
//! thread as a second reference (through the engine's return queue) and is never written
//! again. One spare layer is always kept ahead, so an overdub starts without waiting for
//! memory.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use hyperion_core::{AudioBuffer, AudioView, Event, EventBody};

use crate::session::TrackId;
use crate::stage::{StageNote, StageOutput};

/// Loopers of an engine (one track each).
pub const LOOPERS: usize = 4;
/// Layers of one loop: the first pass and its overdubs.
pub const LOOPER_LAYERS: usize = 8;
/// Note events one MIDI layer holds; further ones are left out.
pub const LOOPER_MIDI_EVENTS: usize = 4096;
/// The longest loop, in seconds at the armed tempo.
pub const LOOPER_MAX_SECONDS: f64 = 64.0;
/// Requests one looper takes per block; further ones are dropped.
pub const LOOPER_REQUESTS: usize = 16;

/// Frames of a layer zeroed at a time, and how many such runs per segment.
const FILL_CHUNK: usize = 16_384;
const FILL_CHUNKS: usize = 4;
/// Level decay per segment.
const LEVEL_DECAY: f32 = 0.85;
/// "No track" in the view.
const NO_TRACK: u64 = u64::MAX;
/// Layers a loop can hold back for the control thread until the return queue has room.
const OUTBOX: usize = 24;
/// Tempo and beat comparisons.
const EPSILON: f64 = 1.0e-9;
/// Added to a frame position before it is cut to a whole frame: rounding noise below a
/// whole frame must not land one frame early.
const FRAME_BIAS: f64 = 1.0e-4;
/// Tempos closer than this are the same tempo.
const SAME_TEMPO: f64 = 1.0e-6;

/// What to loop.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LooperSetup {
    /// The track whose input is looped and that plays the loop.
    pub track: TrackId,
    /// Loop the track's live MIDI (instrument track) instead of the device input.
    pub midi: bool,
    /// Bars, `1..=32`.
    pub bars: u32,
    /// Beats per bar, `1..=16` (from the time signature).
    pub beats_per_bar: u32,
    /// Device input channels of the left and right side (the same channel twice for a mono
    /// source). Channels the device does not have fall back to its last one.
    pub input: [usize; 2],
    /// The tempo the loop is recorded at: the transport's tempo now.
    pub bpm: f64,
}

/// A request to the looper of a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LooperRequest {
    /// Record a new layer on top of the loop (it plays or is stopped).
    Overdub,
    /// The overdub layer is done; the loop plays on.
    EndOverdub,
    /// Stop: a playing loop goes silent, an overdub ends, a recording starts over (it waits
    /// for the next bar again).
    Stop,
    /// A stopped loop plays again.
    Resume,
    /// Drop the overdub in progress, or the last layer (never the first).
    Undo,
    /// Bring the last undone layer back.
    Redo,
    /// Drop the loop; the looper is free again.
    Clear,
}

/// What a looper does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LooperState {
    /// No loop.
    #[default]
    Idle,
    /// Armed: recording starts on the next bar line.
    Waiting,
    /// The first pass is recorded.
    Recording,
    /// The loop plays.
    Playing,
    /// The loop plays and a new layer is recorded.
    Overdubbing,
    /// The loop is kept but silent.
    Stopped,
}

impl LooperState {
    fn from_u32(value: u32) -> Self {
        match value {
            1 => Self::Waiting,
            2 => Self::Recording,
            3 => Self::Playing,
            4 => Self::Overdubbing,
            5 => Self::Stopped,
            _ => Self::Idle,
        }
    }

    fn as_u32(self) -> u32 {
        match self {
            Self::Idle => 0,
            Self::Waiting => 1,
            Self::Recording => 2,
            Self::Playing => 3,
            Self::Overdubbing => 4,
            Self::Stopped => 5,
        }
    }
}

/// Why a loop was not armed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LooperError {
    /// The tempo is not a positive number.
    BadTempo,
    /// The loop would be longer than [`LOOPER_MAX_SECONDS`].
    TooLong,
    /// Every looper holds the loop of another track.
    AllBusy,
    /// The engine's command queue is full; try again.
    QueueFull,
}

impl core::fmt::Display for LooperError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::BadTempo => "the loop tempo is not a positive number",
            Self::TooLong => "the loop is longer than 64 seconds",
            Self::AllBusy => "every looper is in use",
            Self::QueueFull => "the engine's command queue is full",
        })
    }
}

impl std::error::Error for LooperError {}

/// A looper as the view shows it.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct LooperStatus {
    /// What it does.
    pub state: LooperState,
    /// Its track (`None`: free).
    pub track: Option<TrackId>,
    /// It loops MIDI.
    pub midi: bool,
    /// Layers that sound.
    pub active_layers: usize,
    /// Undone layers that [`LooperRequest::Redo`] can bring back.
    pub redo_layers: usize,
    /// Loop length in beats.
    pub loop_beats: f64,
    /// Beat the loop started on (meaningful from [`LooperState::Recording`] on).
    pub start_beat: f64,
    /// Output peak of the loop, decaying.
    pub level: f32,
    /// The tempo the loop was armed at.
    pub record_bpm: f64,
}

impl LooperStatus {
    /// Position inside the loop at transport beat `beat`, `0..1` (0 in front of the loop).
    #[must_use]
    pub fn phase_at(&self, beat: f64) -> f64 {
        let offset = beat - self.start_beat;
        if self.loop_beats <= 0.0 || offset < 0.0 || !offset.is_finite() {
            return 0.0;
        }
        (offset % self.loop_beats) / self.loop_beats
    }
}

/// A finished audio loop: its sounding layers summed.
#[derive(Debug, Clone, PartialEq)]
pub struct LoopAudio {
    /// Left channel, one loop long.
    pub left: Vec<f32>,
    /// Right channel.
    pub right: Vec<f32>,
    /// Sample rate of the audio.
    pub sample_rate: f64,
    /// Loop length in beats.
    pub loop_beats: f64,
    /// Beat the loop started on.
    pub anchor_beat: f64,
}

/// A finished MIDI loop: the notes of its sounding layers.
#[derive(Debug, Clone, PartialEq)]
pub struct LoopNotes {
    /// The notes, in beats from the loop start. A note without its note-off lasts the loop.
    pub notes: Vec<StageNote>,
    /// Loop length in beats.
    pub loop_beats: f64,
    /// Beat the loop started on.
    pub anchor_beat: f64,
}

/// One looper in the view.
#[derive(Debug)]
struct Cell {
    // Written by the control thread.
    track: AtomicU64,
    midi: AtomicBool,
    loop_beats: AtomicU64,
    record_bpm: AtomicU64,
    generation: AtomicU64,
    // Written by the audio thread.
    rt_generation: AtomicU64,
    state: AtomicU32,
    active: AtomicU32,
    redo_limit: AtomicU32,
    start_beat: AtomicU64,
    level: AtomicU32,
    /// Ids of the layers `0..redo_limit`.
    layers: [AtomicU64; LOOPER_LAYERS],
}

impl Cell {
    fn new() -> Self {
        Self {
            track: AtomicU64::new(NO_TRACK),
            midi: AtomicBool::new(false),
            loop_beats: AtomicU64::new(0),
            record_bpm: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            rt_generation: AtomicU64::new(0),
            state: AtomicU32::new(0),
            active: AtomicU32::new(0),
            redo_limit: AtomicU32::new(0),
            start_beat: AtomicU64::new(0),
            level: AtomicU32::new(0),
            layers: core::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    fn status(&self) -> LooperStatus {
        let track = self.track.load(Ordering::Acquire);
        if track == NO_TRACK {
            return LooperStatus::default();
        }
        let mut status = LooperStatus {
            state: LooperState::Waiting,
            track: Some(TrackId(track)),
            midi: self.midi.load(Ordering::Relaxed),
            loop_beats: f64::from_bits(self.loop_beats.load(Ordering::Relaxed)),
            record_bpm: f64::from_bits(self.record_bpm.load(Ordering::Relaxed)),
            ..LooperStatus::default()
        };
        // Until the audio thread has taken the loop over, it waits.
        if self.rt_generation.load(Ordering::Acquire) == self.generation.load(Ordering::Acquire) {
            let active = self.active.load(Ordering::Relaxed) as usize;
            let redo_limit = self.redo_limit.load(Ordering::Relaxed) as usize;
            status.state = LooperState::from_u32(self.state.load(Ordering::Relaxed));
            status.active_layers = active;
            status.redo_layers = redo_limit.saturating_sub(active);
            status.start_beat = f64::from_bits(self.start_beat.load(Ordering::Relaxed));
            status.level = f32::from_bits(self.level.load(Ordering::Relaxed));
        }
        status
    }
}

/// Lock-free view of the engine's loopers, for the UI. Cheap to clone.
#[derive(Debug, Clone)]
pub struct LooperView(Arc<[Cell; LOOPERS]>);

impl Default for LooperView {
    fn default() -> Self {
        Self::new()
    }
}

impl LooperView {
    /// A view of [`LOOPERS`] free loopers.
    #[must_use]
    pub fn new() -> Self {
        Self(Arc::new(core::array::from_fn(|_| Cell::new())))
    }

    /// Looper `index` (`0..LOOPERS`; beyond that: a free looper).
    #[must_use]
    pub fn looper(&self, index: usize) -> LooperStatus {
        self.0.get(index).map(Cell::status).unwrap_or_default()
    }

    /// The looper of `track` and its index.
    #[must_use]
    pub fn of_track(&self, track: TrackId) -> Option<(usize, LooperStatus)> {
        self.0
            .iter()
            .position(|cell| cell.track.load(Ordering::Acquire) == track.0)
            .map(|index| (index, self.looper(index)))
    }
}

/// A note event of a MIDI layer.
#[derive(Debug, Clone, Copy, PartialEq)]
struct LoopEvent {
    /// Beats from the loop start.
    pos: f64,
    on: bool,
    channel: u8,
    key: u8,
    velocity: f32,
}

#[derive(Debug)]
enum LayerBody {
    Audio { left: Vec<f32>, right: Vec<f32> },
    Midi { events: Vec<LoopEvent> },
}

/// One layer of a loop: a loop length of stereo audio, or note events.
#[derive(Debug)]
pub struct LoopLayer {
    id: u64,
    body: LayerBody,
}

impl LoopLayer {
    /// A silent audio layer of `frames` frames, every page touched. Control thread.
    fn audio(id: u64, frames: usize) -> Arc<Self> {
        let channel = || {
            let mut samples = vec![0.0f32; frames];
            // A zeroed allocation maps its pages on the first write: write one sample per
            // page here, so the audio thread never takes that fault.
            for sample in samples.iter_mut().step_by(1024) {
                *sample = std::hint::black_box(0.0);
            }
            samples
        };
        Arc::new(Self {
            id,
            body: LayerBody::Audio {
                left: channel(),
                right: channel(),
            },
        })
    }

    /// An empty MIDI layer with room for [`LOOPER_MIDI_EVENTS`] events. Control thread.
    fn midi(id: u64) -> Arc<Self> {
        Arc::new(Self {
            id,
            body: LayerBody::Midi {
                events: Vec::with_capacity(LOOPER_MIDI_EVENTS),
            },
        })
    }
}

/// Notes the loopers of one slot started and have not ended, per channel and key.
#[derive(Debug)]
struct Held {
    counts: [[u8; 128]; 16],
    any: bool,
    /// The track they sound on.
    track: TrackId,
}

impl Held {
    fn new() -> Self {
        Self {
            counts: [[0; 128]; 16],
            any: false,
            track: TrackId(NO_TRACK),
        }
    }

    /// Counts a looper event; `false` for a note-off of a note the looper did not start.
    fn count(&mut self, event: &LoopEvent) -> bool {
        let Some(count) = self
            .counts
            .get_mut(usize::from(event.channel))
            .and_then(|keys| keys.get_mut(usize::from(event.key)))
        else {
            return false;
        };
        if event.on {
            *count = count.saturating_add(1);
            self.any = true;
            true
        } else if *count == 0 {
            false
        } else {
            *count -= 1;
            true
        }
    }

    /// Note-offs for everything that sounds, at frame 0.
    fn release(&mut self, out: &mut dyn StageOutput) {
        if !self.any {
            return;
        }
        for (channel, keys) in (0u8..).zip(self.counts.iter_mut()) {
            for (key, count) in (0u8..).zip(keys.iter_mut()) {
                if *count != 0 {
                    *count = 0;
                    out.midi(self.track, note_event(0, false, channel, key, 0.0));
                }
            }
        }
        self.any = false;
    }
}

fn note_event(frame: u32, on: bool, channel: u8, key: u8, velocity: f32) -> Event {
    let body = if on {
        EventBody::NoteOn {
            channel,
            key,
            velocity,
            note_id: -1,
            tuning: 0.0,
        }
    } else {
        EventBody::NoteOff {
            channel,
            key,
            velocity: 0.0,
            note_id: -1,
        }
    };
    Event::new(frame, body)
}

/// One transport segment as the loopers see it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LoopBlock<'a> {
    /// Beat of the first frame.
    pub beat: f64,
    /// Beats per frame (positive).
    pub step: f64,
    /// Tempo of the segment.
    pub bpm: f64,
    /// Frames of the segment.
    pub frames: usize,
    /// The transport rolls.
    pub rolling: bool,
    /// The device input of the segment (may be empty).
    pub input: AudioView<'a>,
    /// Live MIDI of the device block: `(frame of the block, track, event)`.
    pub live: &'a [(u32, TrackId, EventBody)],
    /// Frame of the device block the segment starts on.
    pub live_from: u32,
}

/// One loop on the audio thread. Built on the control thread when the loop is armed.
#[derive(Debug)]
pub struct LooperRt {
    generation: u64,
    track: TrackId,
    midi: bool,
    loop_beats: f64,
    beats_per_bar: f64,
    record_bpm: f64,
    loop_frames: usize,
    input: [usize; 2],
    layers: [Option<Arc<LoopLayer>>; LOOPER_LAYERS],
    /// The control thread has its reference of the layer.
    sent: [bool; LOOPER_LAYERS],
    /// Layers for the next overdubs. One is kept ahead; the second place takes the spare
    /// that follows an overdub request before that request is handled.
    spares: [Option<Arc<LoopLayer>>; 2],
    /// Layers on their way to the control thread: `(layer, finished)`; a layer that is not
    /// finished is only dropped there.
    outbox: [Option<(Arc<LoopLayer>, bool)>; OUTBOX],
    requests: [Option<LooperRequest>; LOOPER_REQUESTS],
    state: LooperState,
    active: usize,
    redo_limit: usize,
    start_beat: f64,
    recording_layer: usize,
    /// Frames written into the layer being recorded, up to one loop.
    written: usize,
    overdub_start: usize,
    last_write: Option<usize>,
    fill_layer: usize,
    fill_index: usize,
    fill_remaining: usize,
    level: f32,
}

impl LooperRt {
    /// Position inside the loop at transport beat `beat`, in beats (negative in front of
    /// the loop). Rounding noise around the loop start and seam reads as the start.
    fn position(&self, beat: f64) -> f64 {
        loop_position(beat - self.start_beat, self.loop_beats)
    }

    /// Frame of the loop at loop position `pos` (beats), and the exact place.
    ///
    /// At the armed tempo every frame of the transport is one frame of the loop, give or
    /// take rounding noise: the small bias keeps that noise from landing a frame early.
    fn index_at(&self, pos: f64) -> (usize, f64) {
        #[allow(clippy::cast_precision_loss, reason = "a loop of at most 64 seconds")]
        let exact = pos / self.loop_beats * self.loop_frames as f64;
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "not negative; wrapped into the loop below"
        )]
        let index = (exact + FRAME_BIAS).max(0.0) as usize;
        let index = if index >= self.loop_frames {
            index - self.loop_frames
        } else {
            index
        };
        (index.min(self.loop_frames.saturating_sub(1)), exact)
    }

    fn outbox_free(&self) -> usize {
        self.outbox.iter().filter(|slot| slot.is_none()).count()
    }

    fn post(&mut self, layer: Arc<LoopLayer>, finished: bool) -> Result<(), Arc<LoopLayer>> {
        match self.outbox.iter_mut().find(|slot| slot.is_none()) {
            Some(slot) => {
                *slot = Some((layer, finished));
                Ok(())
            }
            None => Err(layer),
        }
    }

    fn queue(&mut self, request: LooperRequest) {
        if let Some(slot) = self.requests.iter_mut().find(|slot| slot.is_none()) {
            *slot = Some(request);
        }
    }

    /// Zeroes the next run of a layer that ended before a full pass, ahead of the playhead.
    fn fill_chunk(&mut self) {
        if self.fill_remaining == 0 {
            return;
        }
        let count = self
            .fill_remaining
            .min(self.loop_frames - self.fill_index.min(self.loop_frames))
            .min(FILL_CHUNK);
        let range = self.fill_index..self.fill_index + count;
        if let Some(LayerBody::Audio { left, right }) = self
            .layers
            .get_mut(self.fill_layer)
            .and_then(Option::as_mut)
            .and_then(Arc::get_mut)
            .map(|layer| &mut layer.body)
        {
            for channel in [left, right] {
                if let Some(samples) = channel.get_mut(range.clone()) {
                    samples.fill(0.0);
                }
            }
        }
        self.fill_index = (self.fill_index + count) % self.loop_frames.max(1);
        self.fill_remaining -= count.max(1).min(self.fill_remaining);
    }

    /// The layer being written becomes audible.
    fn finish_layer(&mut self, next: LooperState) {
        let layer = self.recording_layer;
        if !self.midi && self.written < self.loop_frames {
            self.fill_layer = layer;
            self.fill_index = (self.overdub_start + self.written) % self.loop_frames.max(1);
            self.fill_remaining = self.loop_frames - self.written;
            for _ in 0..FILL_CHUNKS {
                self.fill_chunk();
            }
        }
        self.active = layer + 1;
        self.redo_limit = layer + 1;
        self.state = next;
    }

    fn clear_events(&mut self, layer: usize) {
        if let Some(LayerBody::Midi { events }) = self
            .layers
            .get_mut(layer)
            .and_then(Option::as_mut)
            .and_then(Arc::get_mut)
            .map(|layer| &mut layer.body)
        {
            events.clear();
        }
    }

    fn start_overdub(&mut self, beat: f64) {
        let layer = self.active;
        if !matches!(self.state, LooperState::Playing | LooperState::Stopped)
            || layer >= LOOPER_LAYERS
            || self.spares.iter().all(Option::is_none)
        {
            return;
        }
        // A new layer drops the redo history (and an overdub that was undone).
        let dropped = self.layers.iter().skip(layer).flatten().count();
        if self.outbox_free() < dropped {
            return;
        }
        for index in layer..LOOPER_LAYERS {
            if let Some(old) = self.layers.get_mut(index).and_then(Option::take) {
                // Room was checked above.
                let _ = self.post(old, false);
            }
            if let Some(sent) = self.sent.get_mut(index) {
                *sent = false;
            }
        }
        if let Some(slot) = self.layers.get_mut(layer) {
            *slot = self.spares.iter_mut().find_map(Option::take);
        }
        self.clear_events(layer);
        self.recording_layer = layer;
        self.written = 0;
        self.last_write = None;
        self.redo_limit = layer;
        let pos = self.position(beat);
        self.overdub_start = if pos < 0.0 { 0 } else { self.index_at(pos).0 };
        self.state = LooperState::Overdubbing;
    }

    fn apply_requests(&mut self, beat: f64, held: &mut Held, out: &mut dyn StageOutput) {
        for index in 0..LOOPER_REQUESTS {
            let Some(request) = self.requests.get_mut(index).and_then(Option::take) else {
                break;
            };
            match request {
                LooperRequest::Overdub => self.start_overdub(beat),
                LooperRequest::EndOverdub => {
                    if self.state == LooperState::Overdubbing {
                        self.finish_layer(LooperState::Playing);
                    }
                }
                LooperRequest::Stop => {
                    match self.state {
                        LooperState::Overdubbing => self.finish_layer(LooperState::Stopped),
                        LooperState::Recording | LooperState::Waiting => {
                            self.active = 0;
                            self.redo_limit = 0;
                            self.state = LooperState::Waiting;
                        }
                        LooperState::Playing => self.state = LooperState::Stopped,
                        LooperState::Idle | LooperState::Stopped => {}
                    }
                    held.release(out);
                }
                LooperRequest::Resume => {
                    if self.state == LooperState::Stopped {
                        self.state = LooperState::Playing;
                    }
                }
                LooperRequest::Undo => {
                    if self.state == LooperState::Overdubbing {
                        // The layer in progress is dropped (the next overdub clears it away).
                        self.state = LooperState::Playing;
                    } else if self.active > 1 && self.fill_remaining == 0 {
                        self.active -= 1;
                    }
                    held.release(out);
                }
                LooperRequest::Redo => {
                    if matches!(self.state, LooperState::Playing | LooperState::Stopped)
                        && self.active < self.redo_limit
                    {
                        self.active += 1;
                    }
                }
                // Handled by the bank.
                LooperRequest::Clear => {}
            }
        }
    }

    /// Plays and records frames `from..to` of an audio segment; the peak it added.
    fn run_audio(
        &mut self,
        block: &LoopBlock<'_>,
        from: usize,
        to: usize,
        scratch: &mut AudioBuffer,
    ) -> f32 {
        let same_tempo = (block.bpm / self.record_bpm - 1.0).abs() < SAME_TEMPO;
        let recording = matches!(
            self.state,
            LooperState::Recording | LooperState::Overdubbing
        );
        let writing = recording && same_tempo;
        let audible = matches!(
            self.state,
            LooperState::Playing | LooperState::Overdubbing | LooperState::Recording
        );
        let overdubbing = self.state == LooperState::Overdubbing;
        let channels = block.input.num_channels();
        let side =
            |channel: usize| (channels > 0).then(|| block.input.channel(channel.min(channels - 1)));
        let (in_left, in_right) = (
            side(self.input.first().copied().unwrap_or(0)),
            side(self.input.get(1).copied().unwrap_or(0)),
        );

        // The layer being written leaves the list while this piece runs.
        let mut open = if recording {
            self.layers
                .get_mut(self.recording_layer)
                .and_then(Option::take)
        } else {
            None
        };
        let mut target =
            open.as_mut()
                .and_then(Arc::get_mut)
                .and_then(|layer| match &mut layer.body {
                    LayerBody::Audio { left, right } => Some((left, right)),
                    LayerBody::Midi { .. } => None,
                });

        let mut peak = 0.0f32;
        let mut scratch = scratch.view_mut();
        let (out_left, out_right) = scratch.channel_pair_mut(0, 1);
        for frame in from..to {
            #[allow(clippy::cast_precision_loss, reason = "a frame inside one block")]
            let beat = block.beat + frame as f64 * block.step;
            let pos = self.position(beat);
            if pos < 0.0 {
                continue;
            }
            let (index, exact) = self.index_at(pos);
            if audible {
                let next = if index + 1 < self.loop_frames {
                    index + 1
                } else {
                    0
                };
                #[allow(clippy::cast_possible_truncation, reason = "a fraction of one frame")]
                let fraction = if same_tempo {
                    0.0
                } else {
                    #[allow(clippy::cast_precision_loss, reason = "a loop of at most 64 seconds")]
                    let whole = index as f64;
                    (exact - whole).clamp(0.0, 1.0) as f32
                };
                let (mut left, mut right) = (0.0f32, 0.0f32);
                for layer in self.layers.iter().take(self.active).flatten() {
                    if let LayerBody::Audio {
                        left: layer_left,
                        right: layer_right,
                    } = &layer.body
                    {
                        left += interpolate(layer_left, index, next, fraction);
                        right += interpolate(layer_right, index, next, fraction);
                    }
                }
                // An overdub layer sounds from its second pass on.
                if overdubbing
                    && self.written >= self.loop_frames
                    && let Some((layer_left, layer_right)) = target.as_ref()
                {
                    left += layer_left.get(index).copied().unwrap_or(0.0);
                    right += layer_right.get(index).copied().unwrap_or(0.0);
                }
                if let Some(sample) = out_left.get_mut(frame) {
                    *sample += left;
                }
                if let Some(sample) = out_right.get_mut(frame) {
                    *sample += right;
                }
                peak = peak.max(left.abs()).max(right.abs());
            }
            if writing && let Some((layer_left, layer_right)) = target.as_mut() {
                let sample = |side: Option<&[f32]>| {
                    side.and_then(|samples| samples.get(frame))
                        .copied()
                        .unwrap_or(0.0)
                };
                let (left, right) = (sample(in_left), sample(in_right));
                if self.written < self.loop_frames {
                    // First pass: written over, whatever the layer held.
                    write(layer_left, layer_right, index, left, right, false);
                    // A frame the beat grid stepped over gets the same sample.
                    if let Some(last) = self.last_write {
                        let skipped = (last + 1) % self.loop_frames;
                        if skipped != index && (skipped + 1) % self.loop_frames == index {
                            write(layer_left, layer_right, skipped, left, right, false);
                        }
                    }
                    self.written += 1;
                } else {
                    write(layer_left, layer_right, index, left, right, true);
                }
                self.last_write = Some(index);
            }
        }
        if let Some(slot) = self.layers.get_mut(self.recording_layer)
            && open.is_some()
        {
            *slot = open;
        }
        peak
    }

    /// Plays and records frames `from..to` of a MIDI segment.
    fn run_midi(
        &mut self,
        block: &LoopBlock<'_>,
        from: usize,
        to: usize,
        held: &mut Held,
        out: &mut dyn StageOutput,
    ) {
        #[allow(clippy::cast_precision_loss, reason = "frames inside one block")]
        let (piece_beat, piece_frames) =
            (block.beat + from as f64 * block.step, (to - from) as f64);
        let first = self.position(piece_beat);
        let overdubbing = self.state == LooperState::Overdubbing;
        if (self.state == LooperState::Playing || overdubbing) && first >= 0.0 {
            // An overdub layer plays what it already holds.
            let layers = (self.active + usize::from(overdubbing)).min(LOOPER_LAYERS);
            for layer in self.layers.iter().take(layers).flatten() {
                let LayerBody::Midi { events } = &layer.body else {
                    continue;
                };
                for event in events {
                    // Frames from the piece's start to the event, around the loop seam.
                    let mut delta = (event.pos - first) / block.step;
                    if delta < -FRAME_BIAS {
                        delta += self.loop_beats / block.step;
                    }
                    if delta + FRAME_BIAS >= piece_frames {
                        continue;
                    }
                    #[allow(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "not negative and smaller than the piece"
                    )]
                    let offset = ((delta + FRAME_BIAS).max(0.0) as usize).min(to - from - 1);
                    if !held.count(event) {
                        continue;
                    }
                    let frame = u32::try_from(from + offset).unwrap_or(u32::MAX);
                    out.midi(
                        self.track,
                        note_event(frame, event.on, event.channel, event.key, event.velocity),
                    );
                }
            }
        }
        if !matches!(
            self.state,
            LooperState::Recording | LooperState::Overdubbing
        ) {
            return;
        }
        let (start_beat, loop_beats, track) = (self.start_beat, self.loop_beats, self.track);
        let Some(LayerBody::Midi { events }) = self
            .layers
            .get_mut(self.recording_layer)
            .and_then(Option::as_mut)
            .and_then(Arc::get_mut)
            .map(|layer| &mut layer.body)
        else {
            return;
        };
        for &(frame, event_track, body) in block.live {
            let Some(frame) = frame
                .checked_sub(block.live_from)
                .map(|frame| frame as usize)
            else {
                continue;
            };
            if event_track != track || frame < from || frame >= to {
                continue;
            }
            let (on, channel, key, velocity) = match body {
                EventBody::NoteOn {
                    channel,
                    key,
                    velocity,
                    ..
                } => (velocity > 0.0, channel, key, velocity),
                EventBody::NoteOff { channel, key, .. } => (false, channel, key, 0.0),
                _ => continue,
            };
            #[allow(clippy::cast_precision_loss, reason = "a frame inside one block")]
            let pos = loop_position(
                block.beat + frame as f64 * block.step - start_beat,
                loop_beats,
            );
            if pos < 0.0 || events.len() >= events.capacity() {
                continue;
            }
            events.push(LoopEvent {
                pos,
                on,
                channel: channel.min(15),
                key: key.min(127),
                velocity: if on { velocity } else { 0.0 },
            });
        }
    }

    /// Finished layers the control thread does not have yet go to the outbox.
    fn seal(&mut self) {
        let recording = matches!(
            self.state,
            LooperState::Recording | LooperState::Overdubbing
        );
        for index in 0..self.active.max(self.redo_limit).min(LOOPER_LAYERS) {
            if self.sent.get(index).copied().unwrap_or(true)
                || (self.fill_remaining > 0 && self.fill_layer == index)
                || (recording && self.recording_layer == index)
            {
                continue;
            }
            let Some(layer) = self.layers.get(index).and_then(Option::as_ref) else {
                continue;
            };
            if self.post(Arc::clone(layer), true).is_ok()
                && let Some(sent) = self.sent.get_mut(index)
            {
                *sent = true;
            }
        }
    }

    fn publish(&self, cell: &Cell) {
        for (slot, layer) in cell.layers.iter().zip(&self.layers) {
            slot.store(
                layer.as_ref().map_or(0, |layer| layer.id),
                Ordering::Relaxed,
            );
        }
        cell.state.store(self.state.as_u32(), Ordering::Relaxed);
        cell.active
            .store(u32::try_from(self.active).unwrap_or(0), Ordering::Relaxed);
        cell.redo_limit.store(
            u32::try_from(self.redo_limit).unwrap_or(0),
            Ordering::Relaxed,
        );
        cell.start_beat
            .store(self.start_beat.to_bits(), Ordering::Relaxed);
        cell.level.store(self.level.to_bits(), Ordering::Relaxed);
        cell.rt_generation.store(self.generation, Ordering::Release);
    }

    /// One transport segment.
    fn process(
        &mut self,
        block: &LoopBlock<'_>,
        held: &mut Held,
        scratch: &mut AudioBuffer,
        out: &mut dyn StageOutput,
    ) {
        self.apply_requests(block.beat, held, out);
        for _ in 0..FILL_CHUNKS {
            self.fill_chunk();
        }
        let frames = block.frames.min(scratch.capacity());
        if !block.rolling || frames == 0 {
            held.release(out);
            self.level = 0.0;
            return;
        }
        if self.state == LooperState::Waiting {
            // The next bar line at or behind the segment's start.
            let start = ((block.beat - EPSILON) / self.beats_per_bar).ceil() * self.beats_per_bar;
            #[allow(clippy::cast_precision_loss, reason = "frames of one block")]
            let end = block.beat + frames as f64 * block.step;
            if start >= end || (block.bpm - self.record_bpm).abs() >= SAME_TEMPO {
                return;
            }
            self.start_beat = start;
            self.written = 0;
            self.last_write = None;
            self.overdub_start = 0;
            self.recording_layer = 0;
            self.clear_events(0);
            self.state = LooperState::Recording;
        }
        if matches!(self.state, LooperState::Idle | LooperState::Stopped) {
            self.level *= LEVEL_DECAY;
            return;
        }

        // The first pass ends on its exact frame (the segment's end included): the rest of
        // the segment plays the loop.
        let mut from = 0;
        let mut peak = 0.0f32;
        if !self.midi {
            scratch.set_frames(frames);
            scratch.clear();
        }
        if self.state == LooperState::Recording {
            let end = self.start_beat + self.loop_beats - EPSILON;
            let at = ((end - block.beat) / block.step).ceil().max(0.0);
            #[allow(clippy::cast_precision_loss, reason = "frames of one block")]
            let inside = at <= frames as f64;
            if inside {
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "not negative and at most the segment"
                )]
                let at = at as usize;
                if at > 0 {
                    peak = self.run(block, 0, at, held, scratch, out);
                }
                self.finish_layer(LooperState::Playing);
                from = at;
            }
        }
        peak = peak.max(self.run(block, from, frames, held, scratch, out));
        if !self.midi {
            if peak > 0.0 {
                out.audio(self.track, 0, &scratch.view());
            }
            self.level = peak.max(self.level * LEVEL_DECAY);
        }
    }

    fn run(
        &mut self,
        block: &LoopBlock<'_>,
        from: usize,
        to: usize,
        held: &mut Held,
        scratch: &mut AudioBuffer,
        out: &mut dyn StageOutput,
    ) -> f32 {
        if from >= to {
            return 0.0;
        }
        if self.midi {
            self.run_midi(block, from, to, held, out);
            0.0
        } else {
            self.run_audio(block, from, to, scratch)
        }
    }
}

/// Position inside a loop of `loop_beats` beats, `offset` beats behind its start (negative:
/// in front of the loop).
fn loop_position(offset: f64, loop_beats: f64) -> f64 {
    if offset < -EPSILON {
        return -1.0;
    }
    let pos = offset.max(0.0) % loop_beats;
    if loop_beats - pos < EPSILON { 0.0 } else { pos }
}

fn interpolate(samples: &[f32], index: usize, next: usize, fraction: f32) -> f32 {
    let here = samples.get(index).copied().unwrap_or(0.0);
    if fraction <= 0.0 {
        return here;
    }
    here + fraction * (samples.get(next).copied().unwrap_or(0.0) - here)
}

fn write(left: &mut [f32], right: &mut [f32], index: usize, l: f32, r: f32, add: bool) {
    for (samples, value) in [(left, l), (right, r)] {
        if let Some(sample) = samples.get_mut(index) {
            *sample = if add { *sample + value } else { value };
        }
    }
}

/// One looper of the engine: the loop it runs and the notes it sounds.
#[derive(Debug)]
struct Slot {
    live: Option<Box<LooperRt>>,
    held: Held,
}

/// The engine's loopers, on the audio thread.
#[derive(Debug)]
pub(crate) struct LooperBank {
    slots: [Slot; LOOPERS],
    scratch: AudioBuffer,
    view: LooperView,
    /// A loop is armed, or notes of a dropped loop still sound.
    busy: bool,
}

impl LooperBank {
    /// The loopers of an engine whose segments hold at most `max_block_frames` frames.
    pub(crate) fn new(max_block_frames: usize, view: &LooperView) -> Self {
        Self {
            slots: core::array::from_fn(|_| Slot {
                live: None,
                held: Held::new(),
            }),
            scratch: AudioBuffer::new(2, max_block_frames.max(1)),
            view: view.clone(),
            busy: false,
        }
    }

    /// There is something to process.
    pub(crate) fn busy(&self) -> bool {
        self.busy
    }

    /// Looper `index` takes over `loop_rt`. Returns what has to go back to the control thread:
    /// the loop it replaces (or `loop_rt` itself when there is no such looper).
    pub(crate) fn arm(&mut self, index: usize, loop_rt: Box<LooperRt>) -> Option<Box<LooperRt>> {
        let Some(slot) = self.slots.get_mut(index) else {
            return Some(loop_rt);
        };
        self.busy = true;
        slot.live.replace(loop_rt)
    }

    /// A spare layer for the loop `generation` of looper `index`; handed back when the loop
    /// is gone or has its spares.
    pub(crate) fn spare(
        &mut self,
        index: usize,
        generation: u64,
        layer: Arc<LoopLayer>,
    ) -> Option<Arc<LoopLayer>> {
        match self
            .slots
            .get_mut(index)
            .and_then(|slot| slot.live.as_mut())
        {
            Some(live) if live.generation == generation => {
                match live.spares.iter_mut().find(|spare| spare.is_none()) {
                    Some(place) => {
                        *place = Some(layer);
                        None
                    }
                    None => Some(layer),
                }
            }
            _ => Some(layer),
        }
    }

    /// A request for the loop `generation` of looper `index`: it is handled at the start of
    /// the next segment. [`LooperRequest::Clear`] returns the loop, for the control thread.
    pub(crate) fn request(
        &mut self,
        index: usize,
        generation: u64,
        request: LooperRequest,
    ) -> Option<Box<LooperRt>> {
        let slot = self.slots.get_mut(index)?;
        let live = slot.live.as_mut()?;
        if live.generation != generation {
            return None;
        }
        if request == LooperRequest::Clear {
            return slot.live.take();
        }
        live.queue(request);
        None
    }

    /// Runs the loopers over one transport segment. Real-time safe.
    pub(crate) fn process(&mut self, block: &LoopBlock<'_>, out: &mut dyn StageOutput) {
        let mut busy = false;
        for (slot, cell) in self.slots.iter_mut().zip(self.view.0.iter()) {
            let track = slot.live.as_ref().map(|live| live.track);
            // Notes of a loop that is gone, or of another track's loop, end first.
            if track != Some(slot.held.track) {
                slot.held.release(out);
                if let Some(track) = track {
                    slot.held.track = track;
                }
            }
            let Some(live) = slot.live.as_deref_mut() else {
                continue;
            };
            busy = true;
            live.process(block, &mut slot.held, &mut self.scratch, out);
            live.seal();
            live.publish(cell);
        }
        self.busy = busy;
    }

    /// The next layer for the control thread: `(looper, finished, layer)`.
    pub(crate) fn pop_outgoing(&mut self) -> Option<(usize, bool, Arc<LoopLayer>)> {
        for (index, slot) in self.slots.iter_mut().enumerate() {
            let Some(live) = slot.live.as_mut() else {
                continue;
            };
            if let Some((layer, finished)) = live.outbox.iter_mut().find_map(Option::take) {
                return Some((index, finished, layer));
            }
        }
        None
    }
}

/// One looper on the control thread.
#[derive(Debug, Default)]
struct ControlSlot {
    track: Option<TrackId>,
    generation: u64,
    midi: bool,
    loop_frames: usize,
    sample_rate: f64,
    /// A spare layer could not be sent; it is sent with the next request.
    owes_spare: bool,
    /// Finished layers, by id.
    finished: Vec<Arc<LoopLayer>>,
}

/// The control side of the engine's loopers (inside the engine handle).
#[derive(Debug)]
pub(crate) struct LooperControl {
    view: LooperView,
    slots: [ControlSlot; LOOPERS],
    generations: u64,
    layer_ids: u64,
}

/// A loop that was built for the engine: what its looper shows once it is sent.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ArmedLoop {
    /// The looper that takes it.
    pub(crate) index: usize,
    /// Its generation.
    pub(crate) generation: u64,
    track: TrackId,
    midi: bool,
    loop_beats: f64,
    loop_frames: usize,
    bpm: f64,
    sample_rate: f64,
}

impl LooperControl {
    pub(crate) fn new(view: &LooperView) -> Self {
        Self {
            view: view.clone(),
            slots: core::array::from_fn(|_| ControlSlot::default()),
            generations: 0,
            layer_ids: 0,
        }
    }

    pub(crate) fn view(&self) -> &LooperView {
        &self.view
    }

    /// The looper of `track`.
    pub(crate) fn index_of(&self, track: TrackId) -> Option<usize> {
        self.slots.iter().position(|slot| slot.track == Some(track))
    }

    /// The loop generation looper `index` runs.
    pub(crate) fn generation(&self, index: usize) -> u64 {
        self.slots.get(index).map_or(0, |slot| slot.generation)
    }

    /// A fresh layer for the loop of looper `index`.
    pub(crate) fn layer(&mut self, index: usize) -> Option<Arc<LoopLayer>> {
        let slot = self.slots.get(index)?;
        slot.track?;
        let (midi, loop_frames) = (slot.midi, slot.loop_frames);
        self.layer_ids += 1;
        Some(if midi {
            LoopLayer::midi(self.layer_ids)
        } else {
            LoopLayer::audio(self.layer_ids, loop_frames)
        })
    }

    /// Whether looper `index` still has to get a spare layer, and marks it.
    pub(crate) fn owes_spare(&mut self, index: usize, owes: Option<bool>) -> bool {
        let Some(slot) = self.slots.get_mut(index) else {
            return false;
        };
        if let Some(owes) = owes {
            slot.owes_spare = owes;
        }
        slot.owes_spare
    }

    /// Builds the loop of `setup` for an engine at `sample_rate`: the looper of its track or
    /// the first free one. Allocates the first layer and a spare. Nothing changes until
    /// [`commit`](Self::commit).
    pub(crate) fn prepare(
        &mut self,
        setup: &LooperSetup,
        sample_rate: f64,
    ) -> Result<(ArmedLoop, Box<LooperRt>), LooperError> {
        if !(setup.bpm.is_finite() && setup.bpm > 0.0 && sample_rate > 0.0) {
            return Err(LooperError::BadTempo);
        }
        let beats_per_bar = f64::from(setup.beats_per_bar.clamp(1, 16));
        let loop_beats = f64::from(setup.bars.clamp(1, 32)) * beats_per_bar;
        let seconds = loop_beats * 60.0 / setup.bpm;
        if seconds > LOOPER_MAX_SECONDS {
            return Err(LooperError::TooLong);
        }
        let index = self
            .index_of(setup.track)
            .or_else(|| self.slots.iter().position(|slot| slot.track.is_none()))
            .ok_or(LooperError::AllBusy)?;
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "at most 64 seconds of frames"
        )]
        let loop_frames = ((seconds * sample_rate).round() as usize).max(64);
        let mut layer = || {
            self.layer_ids += 1;
            if setup.midi {
                LoopLayer::midi(self.layer_ids)
            } else {
                LoopLayer::audio(self.layer_ids, loop_frames)
            }
        };
        let mut layers: [Option<Arc<LoopLayer>>; LOOPER_LAYERS] = core::array::from_fn(|_| None);
        if let Some(first) = layers.first_mut() {
            *first = Some(layer());
        }
        let spares = [Some(layer()), None];
        self.generations += 1;
        let armed = ArmedLoop {
            index,
            generation: self.generations,
            track: setup.track,
            midi: setup.midi,
            loop_beats,
            loop_frames,
            bpm: setup.bpm,
            sample_rate,
        };
        Ok((
            armed,
            Box::new(LooperRt {
                generation: self.generations,
                track: setup.track,
                midi: setup.midi,
                loop_beats,
                beats_per_bar,
                record_bpm: setup.bpm,
                loop_frames,
                input: setup.input,
                layers,
                sent: [false; LOOPER_LAYERS],
                spares,
                outbox: core::array::from_fn(|_| None),
                requests: [None; LOOPER_REQUESTS],
                state: LooperState::Waiting,
                active: 0,
                redo_limit: 0,
                start_beat: 0.0,
                recording_layer: 0,
                written: 0,
                overdub_start: 0,
                last_write: None,
                fill_layer: 0,
                fill_index: 0,
                fill_remaining: 0,
                level: 0.0,
            }),
        ))
    }

    /// The loop of `armed` is on its way to the engine: the looper shows it.
    pub(crate) fn commit(&mut self, armed: &ArmedLoop) {
        let (Some(slot), Some(cell)) = (
            self.slots.get_mut(armed.index),
            self.view.0.get(armed.index),
        ) else {
            return;
        };
        *slot = ControlSlot {
            track: Some(armed.track),
            generation: armed.generation,
            midi: armed.midi,
            loop_frames: armed.loop_frames,
            sample_rate: armed.sample_rate,
            owes_spare: false,
            finished: Vec::with_capacity(LOOPER_LAYERS * 2),
        };
        cell.midi.store(armed.midi, Ordering::Relaxed);
        cell.loop_beats
            .store(armed.loop_beats.to_bits(), Ordering::Relaxed);
        cell.record_bpm
            .store(armed.bpm.to_bits(), Ordering::Relaxed);
        cell.generation.store(armed.generation, Ordering::Release);
        cell.track.store(armed.track.0, Ordering::Release);
    }

    /// Looper `index` is free again.
    pub(crate) fn clear(&mut self, index: usize) {
        if let (Some(slot), Some(cell)) = (self.slots.get_mut(index), self.view.0.get(index)) {
            cell.track.store(NO_TRACK, Ordering::Release);
            *slot = ControlSlot::default();
        }
    }

    /// A layer came back from the audio thread. A finished layer of the running loop is kept
    /// for [`audio`](Self::audio) / [`notes`](Self::notes); everything else is dropped here.
    pub(crate) fn receive(&mut self, index: usize, finished: bool, layer: Arc<LoopLayer>) {
        let (Some(slot), Some(cell)) = (self.slots.get_mut(index), self.view.0.get(index)) else {
            return;
        };
        if !finished || slot.track.is_none() {
            return;
        }
        // Layers the loop no longer holds go.
        let current = |id: u64| {
            cell.layers
                .iter()
                .any(|slot| slot.load(Ordering::Relaxed) == id)
        };
        slot.finished
            .retain(|kept| kept.id != layer.id && current(kept.id));
        slot.finished.push(layer);
    }

    /// The sounding layers of looper `index`, when the loop plays or is stopped and every
    /// one of them is finished.
    fn sounding(&self, index: usize) -> Option<(Vec<&LoopLayer>, LooperStatus)> {
        let (slot, cell) = (self.slots.get(index)?, self.view.0.get(index)?);
        let status = cell.status();
        if !matches!(status.state, LooperState::Playing | LooperState::Stopped)
            || status.active_layers == 0
        {
            return None;
        }
        let layers = cell
            .layers
            .iter()
            .take(status.active_layers)
            .map(|id| {
                let id = id.load(Ordering::Relaxed);
                slot.finished
                    .iter()
                    .find(|layer| layer.id == id)
                    .map(Arc::as_ref)
            })
            .collect::<Option<Vec<_>>>()?;
        Some((layers, status))
    }

    /// The audible audio loop of looper `index`: its sounding layers summed. `None` while
    /// the loop is not finished (waiting, recording, overdubbing) or for a MIDI loop.
    pub(crate) fn audio(&self, index: usize) -> Option<LoopAudio> {
        let (layers, status) = self.sounding(index)?;
        let slot = self.slots.get(index)?;
        let mut left = vec![0.0f32; slot.loop_frames];
        let mut right = vec![0.0f32; slot.loop_frames];
        for layer in layers {
            let LayerBody::Audio {
                left: layer_left,
                right: layer_right,
            } = &layer.body
            else {
                return None;
            };
            for (sum, sample) in left.iter_mut().zip(layer_left) {
                *sum += *sample;
            }
            for (sum, sample) in right.iter_mut().zip(layer_right) {
                *sum += *sample;
            }
        }
        Some(LoopAudio {
            left,
            right,
            sample_rate: slot.sample_rate,
            loop_beats: status.loop_beats,
            anchor_beat: status.start_beat,
        })
    }

    /// The notes of the MIDI loop of looper `index`. `None` while the loop is not finished
    /// or for an audio loop.
    pub(crate) fn notes(&self, index: usize) -> Option<LoopNotes> {
        let (layers, status) = self.sounding(index)?;
        let mut notes = Vec::new();
        for layer in layers {
            let LayerBody::Midi { events } = &layer.body else {
                return None;
            };
            for (at, on) in events.iter().enumerate().filter(|(_, event)| event.on) {
                // Ended by the next note-off of its key and channel (around the loop end
                // too), else held for the loop.
                let length = (1..events.len())
                    .filter_map(|step| events.get((at + step) % events.len()))
                    .find(|off| !off.on && off.key == on.key && off.channel == on.channel)
                    .map_or(status.loop_beats, |off| {
                        (off.pos - on.pos + status.loop_beats) % status.loop_beats
                    });
                notes.push(StageNote {
                    start: on.pos,
                    length: length.max(1.0 / 64.0),
                    key: on.key,
                    velocity: on.velocity,
                    channel: on.channel,
                });
            }
        }
        Some(LoopNotes {
            notes,
            loop_beats: status.loop_beats,
            anchor_beat: status.start_beat,
        })
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "tests"
)]
mod tests {
    use super::*;

    /// 4 kHz, 120 bpm: 2000 frames per beat.
    const RATE: f64 = 4_000.0;
    const BPM: f64 = 120.0;
    const STEP: f64 = BPM / 60.0 / RATE;
    const TRACK: TrackId = TrackId(7);

    #[derive(Default)]
    struct Sink {
        left: Vec<f32>,
        right: Vec<f32>,
        /// `(absolute frame, on, key)`.
        notes: Vec<(usize, bool, u8)>,
        base: usize,
    }

    impl StageOutput for Sink {
        fn audio(&mut self, track: TrackId, offset: usize, audio: &AudioView<'_>) {
            assert_eq!(track, TRACK);
            for (ch, out) in [&mut self.left, &mut self.right].into_iter().enumerate() {
                for (i, sample) in audio.channel(ch).iter().enumerate() {
                    out[self.base + offset + i] += *sample;
                }
            }
        }

        fn midi(&mut self, track: TrackId, event: Event) {
            assert_eq!(track, TRACK);
            match event.body {
                EventBody::NoteOn { key, .. } => {
                    self.notes
                        .push((self.base + event.frame as usize, true, key));
                }
                EventBody::NoteOff { key, .. } => {
                    self.notes
                        .push((self.base + event.frame as usize, false, key));
                }
                _ => {}
            }
        }
    }

    /// The input at absolute frame `frame`: never zero, different on the two sides.
    fn input_at(frame: usize) -> (f32, f32) {
        let x = (frame % 1009) as f32 / 1009.0 + 0.1;
        (x, -x * 0.5)
    }

    struct Rig {
        control: LooperControl,
        bank: LooperBank,
        sink: Sink,
        /// Absolute frame of the next block; beat = frame * STEP.
        frame: usize,
        bpm: f64,
        live: Vec<(usize, EventBody)>,
    }

    impl Rig {
        fn new() -> Self {
            let view = LooperView::new();
            Self {
                control: LooperControl::new(&view),
                bank: LooperBank::new(512, &view),
                sink: Sink::default(),
                frame: 0,
                bpm: BPM,
                live: Vec::new(),
            }
        }

        fn arm(&mut self, midi: bool, bars: u32) -> usize {
            let (armed, rt) = self
                .control
                .prepare(
                    &LooperSetup {
                        track: TRACK,
                        midi,
                        bars,
                        beats_per_bar: 4,
                        input: [0, 1],
                        bpm: BPM,
                    },
                    RATE,
                )
                .unwrap();
            self.control.commit(&armed);
            assert!(self.bank.arm(armed.index, rt).is_none());
            armed.index
        }

        fn request(&mut self, request: LooperRequest) {
            let index = self.control.index_of(TRACK).unwrap();
            let generation = self.control.generation(index);
            if request == LooperRequest::Clear {
                assert!(self.bank.request(index, generation, request).is_some());
                self.control.clear(index);
                return;
            }
            assert!(self.bank.request(index, generation, request).is_none());
            if request == LooperRequest::Overdub {
                let layer = self.control.layer(index).unwrap();
                drop(self.bank.spare(index, generation, layer));
            }
        }

        /// Runs the transport to absolute frame `end` in blocks of `block` frames.
        fn run_to(&mut self, end: usize, block: usize, rolling: bool) {
            while self.frame < end {
                let frames = block.min(end - self.frame);
                let mut input = AudioBuffer::new(2, frames);
                for i in 0..frames {
                    let (l, r) = input_at(self.frame + i);
                    input.channel_mut(0)[i] = l;
                    input.channel_mut(1)[i] = r;
                }
                let live: Vec<(u32, TrackId, EventBody)> = self
                    .live
                    .iter()
                    .filter(|(at, _)| *at >= self.frame && *at < self.frame + frames)
                    .map(|(at, body)| ((at - self.frame) as u32 + 5, TRACK, *body))
                    .collect();
                self.sink.left.resize(self.frame + frames, 0.0);
                self.sink.right.resize(self.frame + frames, 0.0);
                self.sink.base = self.frame;
                self.bank.process(
                    &LoopBlock {
                        beat: self.frame as f64 * STEP,
                        step: STEP * self.bpm / BPM,
                        bpm: self.bpm,
                        frames,
                        rolling,
                        input: input.view(),
                        live: &live,
                        live_from: 5,
                    },
                    &mut self.sink,
                );
                while let Some((index, finished, layer)) = self.bank.pop_outgoing() {
                    self.control.receive(index, finished, layer);
                }
                self.frame += frames;
            }
        }

        fn status(&self) -> LooperStatus {
            self.control.view().of_track(TRACK).unwrap().1
        }
    }

    fn note(on: bool, key: u8) -> EventBody {
        if on {
            EventBody::NoteOn {
                channel: 0,
                key,
                velocity: 0.5,
                note_id: -1,
                tuning: 0.0,
            }
        } else {
            EventBody::NoteOff {
                channel: 0,
                key,
                velocity: 0.0,
                note_id: -1,
            }
        }
    }

    /// One bar is 4 beats = 8000 frames.
    const BAR: usize = 8_000;

    #[test]
    fn a_loop_records_from_the_next_bar_and_then_plays_what_it_heard() {
        let mut rig = Rig::new();
        rig.arm(false, 1);
        assert_eq!(rig.status().state, LooperState::Waiting);
        // The transport starts half way into bar 0: recording waits for bar 1.
        rig.frame = 1_000;
        rig.run_to(BAR - 1, 64, true);
        assert_eq!(rig.status().state, LooperState::Waiting);
        rig.run_to(BAR + 100, 64, true);
        let status = rig.status();
        assert_eq!(status.state, LooperState::Recording);
        assert_eq!((status.start_beat, status.loop_beats), (4.0, 4.0));
        assert!(rig.control.audio(0).is_none());

        rig.run_to(4 * BAR, 64, true);
        let status = rig.status();
        assert_eq!(status.state, LooperState::Playing);
        assert_eq!((status.active_layers, status.redo_layers), (1, 0));
        assert!((status.phase_at(8.0 + 1.0) - 0.25).abs() < 1e-9);
        // Silent until the first pass is over, then the input of one loop earlier.
        assert!(rig.sink.left[..2 * BAR].iter().all(|s| *s == 0.0));
        for frame in 2 * BAR..4 * BAR {
            let (l, r) = input_at(BAR + (frame % BAR));
            assert_eq!(
                (rig.sink.left[frame], rig.sink.right[frame]),
                (l, r),
                "{frame}"
            );
        }

        // The finished loop, for the control thread.
        let audio = rig.control.audio(0).unwrap();
        assert_eq!((audio.left.len(), audio.sample_rate), (BAR, RATE));
        assert_eq!((audio.loop_beats, audio.anchor_beat), (4.0, 4.0));
        assert_eq!(audio.left[10], input_at(BAR + 10).0);
        assert_eq!(audio.right[BAR - 1], input_at(2 * BAR - 1).1);
        assert!(rig.control.notes(0).is_none());
    }

    #[test]
    fn the_result_does_not_depend_on_the_block_size() {
        let play = |block: usize| {
            let mut rig = Rig::new();
            rig.arm(false, 1);
            rig.frame = 1_000;
            rig.run_to(4 * BAR + 300, block, true);
            (rig.sink.left, rig.sink.right)
        };
        let reference = play(64);
        for block in [1, 37, 512] {
            assert!(play(block) == reference, "block size {block}");
        }
    }

    #[test]
    fn an_overdub_adds_a_layer_that_undo_and_redo_step_through() {
        let mut rig = Rig::new();
        rig.arm(false, 1);
        rig.run_to(2 * BAR, 64, true);
        assert_eq!(rig.status().state, LooperState::Playing);

        // Overdub from a quarter into the loop for half a loop: the rest of the layer is
        // silent although the layer was never cleared.
        rig.run_to(2 * BAR + 2_000, 64, true);
        rig.request(LooperRequest::Overdub);
        rig.run_to(2 * BAR + 6_000, 64, true);
        assert_eq!(rig.status().state, LooperState::Overdubbing);
        assert!(rig.control.audio(0).is_none());
        rig.request(LooperRequest::EndOverdub);
        rig.run_to(4 * BAR, 64, true);
        let status = rig.status();
        assert_eq!(status.state, LooperState::Playing);
        assert_eq!((status.active_layers, status.redo_layers), (2, 0));

        let first = |at: usize| input_at(at % BAR).0;
        let second = |at: usize| {
            if (2_000..6_000).contains(&(at % BAR)) {
                input_at(2 * BAR + at % BAR).0
            } else {
                0.0
            }
        };
        for frame in 3 * BAR..4 * BAR {
            assert_eq!(
                rig.sink.left[frame],
                first(frame) + second(frame),
                "{frame}"
            );
        }
        let both = rig.control.audio(0).unwrap();
        assert_eq!(both.left[3_000], first(3_000) + second(3_000));

        rig.request(LooperRequest::Undo);
        rig.run_to(5 * BAR, 64, true);
        let status = rig.status();
        assert_eq!((status.active_layers, status.redo_layers), (1, 1));
        for frame in 4 * BAR + 64..5 * BAR {
            assert_eq!(rig.sink.left[frame], first(frame), "{frame}");
        }
        assert_eq!(rig.control.audio(0).unwrap().left[3_000], first(3_000));
        // The first layer stays.
        rig.request(LooperRequest::Undo);
        rig.run_to(5 * BAR + 64, 64, true);
        assert_eq!(rig.status().active_layers, 1);

        rig.request(LooperRequest::Redo);
        rig.run_to(6 * BAR, 64, true);
        assert_eq!(rig.status().active_layers, 2);
        for frame in 5 * BAR + 128..6 * BAR {
            assert_eq!(
                rig.sink.left[frame],
                first(frame) + second(frame),
                "{frame}"
            );
        }

        // A new overdub after an undo drops the layer that could be redone.
        rig.request(LooperRequest::Undo);
        rig.run_to(6 * BAR + 64, 64, true);
        rig.request(LooperRequest::Overdub);
        rig.run_to(8 * BAR + 64, 64, true);
        rig.request(LooperRequest::EndOverdub);
        rig.run_to(8 * BAR + 128, 64, true);
        let status = rig.status();
        assert_eq!((status.active_layers, status.redo_layers), (2, 0));
        // Two passes of the new layer: sound on sound.
        let frame = 2_000;
        let layered = input_at(6 * BAR + frame).0 + input_at(7 * BAR + frame).0;
        let sum = rig.control.audio(0).unwrap().left[frame];
        assert!((sum - (first(frame) + layered)).abs() < 1e-6);
    }

    #[test]
    fn stop_resume_and_clear() {
        let mut rig = Rig::new();
        rig.arm(false, 1);
        // Stop while the first pass records: it starts over on the next bar.
        rig.run_to(3_000, 64, true);
        rig.request(LooperRequest::Stop);
        rig.run_to(3_064, 64, true);
        assert_eq!(rig.status().state, LooperState::Waiting);
        rig.run_to(2 * BAR + 64, 64, true);
        let status = rig.status();
        assert_eq!(
            (status.state, status.start_beat),
            (LooperState::Playing, 4.0)
        );

        rig.request(LooperRequest::Stop);
        rig.run_to(3 * BAR, 64, true);
        assert_eq!(rig.status().state, LooperState::Stopped);
        assert!(rig.sink.left[2 * BAR + 128..].iter().all(|s| *s == 0.0));
        assert!(rig.control.audio(0).is_some());
        rig.request(LooperRequest::Resume);
        rig.run_to(3 * BAR + 500, 64, true);
        assert_eq!(rig.sink.left[3 * BAR + 400], input_at(BAR + 400).0);

        // While the transport stands the loop is silent and keeps its state.
        rig.run_to(3 * BAR + 1_000, 64, false);
        assert_eq!(rig.status().state, LooperState::Playing);
        assert!(rig.sink.left[3 * BAR + 500..].iter().all(|s| *s == 0.0));

        rig.request(LooperRequest::Clear);
        assert!(rig.control.view().of_track(TRACK).is_none());
        assert_eq!(rig.control.view().looper(0).state, LooperState::Idle);
        rig.run_to(3 * BAR + 2_000, 64, true);
        assert!(rig.sink.left[3 * BAR + 1_000..].iter().all(|s| *s == 0.0));
    }

    #[test]
    fn recording_waits_for_the_armed_tempo_and_another_tempo_repitches() {
        let mut rig = Rig::new();
        rig.arm(false, 1);
        rig.bpm = 100.0;
        rig.run_to(600, 64, true);
        assert_eq!(rig.status().state, LooperState::Waiting);
        rig.bpm = BPM;
        rig.run_to(2 * BAR, 64, true);
        assert_eq!(rig.status().state, LooperState::Playing);
        // At half the tempo the loop is read at half speed: every loop frame twice.
        rig.bpm = 60.0;
        let from = rig.frame;
        // This block starts on the loop start; the step halves, so the loop position moves
        // half a frame per frame.
        rig.run_to(from + 64, 64, true);
        let a = rig.sink.left[from + 10];
        let b = rig.sink.left[from + 12];
        let expected = |offset: usize| input_at(BAR + offset / 2).0;
        assert!((a - expected(10)).abs() < 1e-4, "{a}");
        assert!((b - expected(12)).abs() < 1e-4, "{b}");
    }

    #[test]
    fn a_midi_loop_replays_its_notes_and_ends_them_on_a_stop() {
        let mut rig = Rig::new();
        rig.arm(true, 1);
        // A note in front of the loop is not part of it.
        rig.live = vec![
            (500, note(true, 50)),
            (600, note(false, 50)),
            (BAR + 1_000, note(true, 60)),
            (BAR + 3_000, note(false, 60)),
            (BAR + 7_900, note(true, 64)),
        ];
        rig.frame = 100;
        rig.run_to(2 * BAR, 64, true);
        assert_eq!(rig.status().state, LooperState::Playing);
        assert!(rig.sink.notes.is_empty());
        rig.run_to(3 * BAR + 2_000, 64, true);
        assert_eq!(
            rig.sink.notes,
            vec![
                (2 * BAR + 1_000, true, 60),
                (2 * BAR + 3_000, false, 60),
                (2 * BAR + 7_900, true, 64),
                (3 * BAR + 1_000, true, 60),
            ]
        );

        // The notes for the control thread: key 64 has no note-off and lasts the loop.
        let notes = rig.control.notes(0).unwrap();
        assert_eq!((notes.loop_beats, notes.anchor_beat), (4.0, 4.0));
        assert_eq!(notes.notes.len(), 2);
        for (note, (start, length, key)) in
            notes.notes.iter().zip([(0.5, 1.0, 60), (3.95, 4.0, 64)])
        {
            assert!((note.start - start).abs() < 1e-9, "{note:?}");
            assert!((note.length - length).abs() < 1e-9, "{note:?}");
            assert_eq!((note.key, note.velocity, note.channel), (key, 0.5, 0));
        }
        assert!(rig.control.audio(0).is_none());

        // Stop ends what sounds: 60 once (its second note-on is still open) and 64.
        rig.sink.notes.clear();
        rig.request(LooperRequest::Stop);
        rig.run_to(3 * BAR + 2_064, 64, true);
        let mut ended = rig.sink.notes.clone();
        ended.sort_unstable();
        assert_eq!(
            ended,
            vec![(3 * BAR + 2_000, false, 60), (3 * BAR + 2_000, false, 64)]
        );
        rig.sink.notes.clear();
        rig.run_to(4 * BAR, 64, true);
        assert!(rig.sink.notes.is_empty());
    }

    #[test]
    fn a_midi_loop_plays_the_same_at_every_block_size() {
        let play = |block: usize| {
            let mut rig = Rig::new();
            rig.arm(true, 1);
            rig.live = vec![
                (BAR, note(true, 60)),
                (BAR + 1, note(false, 60)),
                (BAR + 4_321, note(true, 62)),
                (BAR + 7_999, note(false, 62)),
            ];
            // Recording starts on bar 1.
            rig.frame = 100;
            rig.run_to(4 * BAR, block, true);
            // The track sorts its events by frame, events of one frame in the order they
            // came in.
            let mut notes = rig.sink.notes;
            notes.sort_by_key(|(frame, _, _)| *frame);
            notes
        };
        let reference = play(64);
        assert_eq!(reference.len(), 8);
        assert_eq!(reference[0], (2 * BAR, true, 60));
        for block in [1, 37, 512] {
            assert_eq!(play(block), reference, "block size {block}");
        }
    }

    #[test]
    fn a_midi_overdub_adds_notes_and_a_cleared_loop_ends_its_notes() {
        let mut rig = Rig::new();
        rig.arm(true, 1);
        rig.live = vec![
            (100, note(true, 60)),
            (2 * BAR + 4_000, note(true, 67)),
            (2 * BAR + 4_500, note(false, 67)),
        ];
        rig.run_to(2 * BAR, 64, true);
        rig.request(LooperRequest::Overdub);
        rig.run_to(3 * BAR, 64, true);
        rig.request(LooperRequest::EndOverdub);
        rig.sink.notes.clear();
        rig.run_to(4 * BAR, 64, true);
        assert_eq!(
            rig.sink.notes,
            vec![
                (3 * BAR + 100, true, 60),
                (3 * BAR + 4_000, true, 67),
                (3 * BAR + 4_500, false, 67),
            ]
        );
        assert_eq!(rig.control.notes(0).unwrap().notes.len(), 2);

        // Key 60 sounds (started on every pass, never ended): clearing the loop ends it.
        rig.sink.notes.clear();
        rig.request(LooperRequest::Clear);
        rig.run_to(4 * BAR + 64, 64, true);
        assert_eq!(rig.sink.notes, vec![(4 * BAR, false, 60)]);
    }

    #[test]
    fn setups_are_checked_and_loopers_are_shared_out() {
        let view = LooperView::new();
        let mut control = LooperControl::new(&view);
        let setup = |track: u64, bars: u32, bpm: f64| LooperSetup {
            track: TrackId(track),
            midi: true,
            bars,
            beats_per_bar: 4,
            input: [0, 0],
            bpm,
        };
        assert_eq!(
            control.prepare(&setup(1, 4, 0.0), RATE).unwrap_err(),
            LooperError::BadTempo
        );
        // 32 bars at 100 bpm are 76.8 seconds.
        assert_eq!(
            control.prepare(&setup(1, 32, 100.0), RATE).unwrap_err(),
            LooperError::TooLong
        );
        for track in 1..=4 {
            let (armed, _) = control.prepare(&setup(track, 4, 120.0), RATE).unwrap();
            assert_eq!(armed.index as u64, track - 1);
            control.commit(&armed);
        }
        assert_eq!(
            control.prepare(&setup(5, 4, 120.0), RATE).unwrap_err(),
            LooperError::AllBusy
        );
        // The looper of a track is armed again in place.
        let (again, _) = control.prepare(&setup(3, 2, 120.0), RATE).unwrap();
        assert_eq!(again.index, 2);
        control.commit(&again);
        assert_eq!(view.looper(2).loop_beats, 8.0);
        assert_eq!(view.looper(2).state, LooperState::Waiting);
        control.clear(1);
        assert_eq!(
            control.prepare(&setup(5, 4, 120.0), RATE).unwrap().0.index,
            1
        );
    }

    /// Bytes of audio the loop of `rt` holds (layers, spares, outbox) and weak handles of
    /// every one of those layers.
    fn held(rt: &LooperRt) -> (usize, Vec<std::sync::Weak<LoopLayer>>) {
        let layers = rt
            .layers
            .iter()
            .chain(&rt.spares)
            .flatten()
            .chain(rt.outbox.iter().flatten().map(|(layer, _)| layer));
        let mut bytes = 0;
        let mut weak = Vec::new();
        for layer in layers {
            if let LayerBody::Audio { left, right } = &layer.body {
                bytes += (left.capacity() + right.capacity()) * core::mem::size_of::<f32>();
            }
            weak.push(Arc::downgrade(layer));
        }
        (bytes, weak)
    }

    /// 1.x: after an undo, a new overdub of only three blocks drops
    /// the layer that could be redone and is kept as a layer of its own, heard where it was
    /// played and silent elsewhere.
    #[test]
    fn a_short_overdub_is_kept_and_drops_the_redo_layer() {
        let mut rig = Rig::new();
        rig.arm(false, 1);
        rig.run_to(2 * BAR, 64, true);
        rig.request(LooperRequest::Overdub);
        rig.run_to(3 * BAR, 64, true);
        rig.request(LooperRequest::EndOverdub);
        rig.run_to(3 * BAR + 64, 64, true);
        rig.request(LooperRequest::Undo);
        rig.run_to(3 * BAR + 2_000, 64, true);
        let status = rig.status();
        assert_eq!((status.active_layers, status.redo_layers), (1, 1));

        // Three blocks of 64 frames, from frame 2000 of the loop.
        rig.request(LooperRequest::Overdub);
        rig.run_to(3 * BAR + 2_192, 64, true);
        rig.request(LooperRequest::EndOverdub);
        rig.run_to(5 * BAR, 64, true);
        let status = rig.status();
        assert_eq!(status.state, LooperState::Playing);
        assert_eq!((status.active_layers, status.redo_layers), (2, 0));
        let first = |at: usize| input_at(at % BAR).0;
        let short = |at: usize| {
            if (2_000..2_192).contains(&(at % BAR)) {
                input_at(3 * BAR + at % BAR).0
            } else {
                0.0
            }
        };
        for frame in 4 * BAR..5 * BAR {
            assert_eq!(rig.sink.left[frame], first(frame) + short(frame), "{frame}");
        }
        let audio = rig.control.audio(0).unwrap();
        assert_eq!(audio.left[2_100], first(2_100) + short(2_100));
        assert_eq!(audio.left[5_000], first(5_000));
    }

    /// 1.x: a one-bar stereo loop holds its layer and one
    /// spare, at most the layer limit plus the spares however much is overdubbed, and Clear
    /// hands everything back so the control thread frees every layer.
    #[test]
    fn looper_memory_is_bounded_and_clear_frees_every_layer() {
        let mut rig = Rig::new();
        rig.arm(false, 1);
        // 8000 frames, two channels of f32.
        let layer_bytes = BAR * 2 * 4;
        let live = |rig: &Rig| held(rig.bank.slots[0].live.as_deref().unwrap());
        assert_eq!(live(&rig).0, 2 * layer_bytes);
        rig.run_to(2 * BAR, 64, true);
        assert_eq!(rig.status().state, LooperState::Playing);
        // The control thread keeps a reference of the finished layer, it does not copy it.
        assert_eq!(live(&rig).0, 2 * layer_bytes);
        for pass in 0..LOOPER_LAYERS + 2 {
            rig.request(LooperRequest::Overdub);
            rig.run_to(rig.frame + BAR, 64, true);
            rig.request(LooperRequest::EndOverdub);
            rig.run_to(rig.frame + 64, 64, true);
            let (bytes, _) = live(&rig);
            assert!(
                bytes <= (LOOPER_LAYERS + 2) * layer_bytes,
                "pass {pass}: {bytes} bytes"
            );
        }
        assert_eq!(rig.status().active_layers, LOOPER_LAYERS);

        let (_, weak) = live(&rig);
        let finished: Vec<_> = rig.control.slots[0]
            .finished
            .iter()
            .map(Arc::downgrade)
            .collect();
        assert!(weak.len() >= LOOPER_LAYERS);
        let index = rig.control.index_of(TRACK).unwrap();
        let generation = rig.control.generation(index);
        let gone = rig.bank.request(index, generation, LooperRequest::Clear);
        assert!(gone.is_some());
        rig.control.clear(index);
        rig.run_to(rig.frame + 64, 64, true);
        assert!(!rig.bank.busy());
        assert_eq!(rig.control.view().looper(0).state, LooperState::Idle);
        drop(gone);
        let alive = weak
            .iter()
            .chain(&finished)
            .filter(|layer| layer.upgrade().is_some())
            .count();
        assert_eq!(alive, 0);
    }

    /// 1.x: a 2-bar loop in 3/4 at 97 bpm arms, waits for a bar line
    /// of 3/4, records one loop and plays at 22.05, 44.1, 88.2 and 192 kHz.
    #[test]
    fn loops_arm_and_record_at_odd_rates_tempos_and_meters() {
        for rate in [22_050.0, 44_100.0, 88_200.0, 192_000.0] {
            let view = LooperView::new();
            let mut control = LooperControl::new(&view);
            let mut bank = LooperBank::new(512, &view);
            let (armed, rt) = control
                .prepare(
                    &LooperSetup {
                        track: TRACK,
                        midi: false,
                        bars: 2,
                        beats_per_bar: 3,
                        input: [0, 1],
                        bpm: 97.0,
                    },
                    rate,
                )
                .unwrap();
            control.commit(&armed);
            assert!(bank.arm(armed.index, rt).is_none());
            let loop_frames = (6.0 * 60.0 / 97.0 * rate).round() as usize;
            let step = 97.0 / 60.0 / rate;
            let mut sink = Sink::default();
            let mut frame = (1.2 / step).round() as usize;
            let mut input = AudioBuffer::new(2, 512);
            // Beat 1.2: the next bar of 3/4 is beat 3; one loop is 6 beats.
            while (frame as f64) * step < 10.0 {
                for i in 0..512 {
                    let (l, r) = input_at(frame + i);
                    input.channel_mut(0)[i] = l;
                    input.channel_mut(1)[i] = r;
                }
                sink.left.resize(frame + 512, 0.0);
                sink.right.resize(frame + 512, 0.0);
                sink.base = frame;
                bank.process(
                    &LoopBlock {
                        beat: frame as f64 * step,
                        step,
                        bpm: 97.0,
                        frames: 512,
                        rolling: true,
                        input: input.view(),
                        live: &[],
                        live_from: 0,
                    },
                    &mut sink,
                );
                while let Some((index, finished, layer)) = bank.pop_outgoing() {
                    control.receive(index, finished, layer);
                }
                frame += 512;
            }
            let status = view.of_track(TRACK).unwrap().1;
            assert_eq!(status.state, LooperState::Playing, "{rate} Hz");
            assert_eq!(
                (status.start_beat, status.loop_beats, status.active_layers),
                (3.0, 6.0, 1),
                "{rate} Hz"
            );
            let audio = control.audio(0).unwrap();
            assert_eq!(audio.left.len(), loop_frames, "{rate} Hz");
            assert_eq!(audio.sample_rate, rate);
            // Every frame of the loop was recorded (the input is never 0).
            assert!(audio.left.iter().all(|s| *s != 0.0), "{rate} Hz");
        }
    }
}
