//! The real-time engine ([`Engine`]) and its control-side handle ([`EngineHandle`]).
//!
//! [`Engine::new`] builds both halves. The engine moves to the audio thread (it implements
//! [`AudioCallback`]) or to an offline render thread; the handle stays with the control/UI thread.
//! They share only lock-free queues and atomics:
//!
//! ```text
//!  EngineHandle ──Command──▶ Engine          (SPSC, drained at block start)
//!  EngineHandle ◀─Telemetry─ Engine          (SPSC, one frame per block)
//!  EngineHandle ◀──Garbage── Engine          (SPSC, replaced objects freed off-RT)
//!  EngineHandle ◀─atomics─── EngineShared    (latest values: playhead, meters, load)
//! ```
//!
//! [`Engine::run_device_block`] is the single entry point for live and offline processing, so an
//! offline render runs exactly the code the device callback runs.

use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use hyperion_audio_io::{AudioCallback, AudioIo, StreamTime};
use hyperion_core::{
    AudioBuffer, AudioView, AudioViewMut, Event, EventBody, ProcessMode, TimeSignature,
};

use hyperion_rt::spsc::{self, Consumer, Producer};
use hyperion_rt::{AtomicF32, AtomicF64, DenormalGuard};

use crate::audition::{
    AuditionParams, AuditionShaping, AuditionSource, AuditionVoice, PreviewRegion, PreviewStatus,
};
use crate::input::InputMixerRt;
use crate::live_delay::{DelayedLiveMidi, LaneKey, LaneReleases, LiveItem};
use crate::loop_bridge::{self, LoopBridge};
use crate::loopback::{LoopbackError, LoopbackPoll, LoopbackProbe};
use crate::looper::{
    LOOPER_LAYERS, LoopAudio, LoopBlock, LoopNotes, LooperBank, LooperControl, LooperError,
    LooperRequest, LooperSetup, LooperState, LooperView,
};
use crate::metronome::{self, CountIn};
use crate::pattern::timing::LoopSamples;
use crate::pattern::{PATTERN_COUNT, PatternLoop, PatternSetSnapshot, advance_pattern_cursor};
use crate::plan::{
    PatternPosition, PlanConfig, SessionCompiler, SessionPlan, TempoFollow, TrackChange,
};
use crate::protocol::{Command, Garbage, SendError, Telemetry};
use crate::record::RecorderRt;
use crate::record::capture::{CaptureBlock, CaptureMonitor, CaptureSession, CaptureTap};
use crate::record::retro::{
    RETRO_LOOPING, RETRO_PLAYING, RETRO_RECORDING, RetroAudio, RetroAudioRing, RetroMidiRing,
};
use crate::reference::SetReferenceError;
use crate::session::TrackId;
use crate::stage::{StageOutput, StageRequest, StageRt};
use crate::sync_clock::{ClockFacts, SyncClockOut};
use crate::tempo::TempoMap;
use crate::transport::{PlayState, Segment, SegmentKind, Transport, TransportCommand};
use hyperion_dsp::translation_check::{TranslationCheck, TranslationCheckControl};

/// Legacy default tempo of a new transport.
pub const DEFAULT_BPM: f64 = 124.0;

/// Upper bound of commands applied per block (keeps the block's work bounded).
pub const MAX_COMMANDS_PER_BLOCK: usize = 1024;

/// The longest a live Play waits for the streamed clips under the playhead to have their
/// first block of audio, in seconds. The transport stays stopped meanwhile (the audio thread
/// only asks the readers at each block, it never blocks); after this long it starts anyway
/// and the start is counted in [`EngineShared::play_wait_timeouts`]. In-memory clips are
/// always ready, so a session without streamed media starts in the block of its Play.
pub const PLAY_SOURCE_WAIT_SECONDS: f64 = 0.25;

/// Engine configuration, fixed for the lifetime of an [`Engine`].
#[derive(Debug, Clone, PartialEq)]
pub struct EngineConfig {
    /// Sample rate in Hz.
    pub sample_rate: f64,
    /// Largest block processed at once; larger device blocks are split internally.
    pub max_block_frames: u32,
    /// Live or offline processing.
    pub mode: ProcessMode,
    /// Command queue capacity.
    pub command_capacity: usize,
    /// Telemetry queue capacity (frames).
    pub telemetry_capacity: usize,
}

/// Live MIDI events the engine takes in per device block (and the capacity of the input queue).
pub const LIVE_MIDI_CAPACITY: usize = 1024;

/// The input port of an editor's audition ([`LiveMidiSender::send_checked`]): it plays like any
/// live event but never reaches the recorder.
pub const AUDITION_PORT: u16 = u16::MAX;

/// One live MIDI input event for an instrument track (keyboard, controller, pad).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LiveMidiEvent {
    /// The instrument track that plays it. Events for unknown or other kinds of tracks are
    /// dropped.
    pub track: TrackId,
    /// The event (its frame is set by the engine).
    pub body: EventBody,
    /// When it happened, on the host clock the audio backend stamps its periods with
    /// (`StreamTime::host_time_ns`); 0 = unknown, played at the start of the next block.
    pub host_time_ns: u64,
    /// Input port, for the recorder's per-port arming.
    pub port: u16,
}

/// How long a pattern lane card's preview note sounds before the engine ends it
/// ([`LiveMidiSender::preview_lane`]; legacy pad preview release: 220 ms).
pub const LANE_PREVIEW_RELEASE_MS: u32 = 220;

/// One live note for a lane of a pattern (a keyboard or port playing the slot selected in
/// Pattern view), sent with [`LiveMidiSender::send_lane`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LiveLaneNote {
    /// Pattern index, as in [`crate::protocol::Command::PatternLaneNote`].
    pub pattern: u8,
    /// Lane index inside the pattern.
    pub lane: u32,
    /// A note-on (velocity above 0) or a note-off; other events are dropped.
    pub body: EventBody,
    /// When it happened, on the host clock, as [`LiveMidiEvent::host_time_ns`]; 0 = the start
    /// of the next block.
    pub host_time_ns: u64,
}

/// The input end of the engine's live MIDI queue, for the MIDI input thread.
///
/// An event joins the track's MIDI behind its clip and pattern notes and in front of its MIDI
/// FX chain, whether the transport runs or not, and goes to the attached recorder. Its
/// position inside the block follows its time stamp: an event stamped during the previous
/// period lands at the matching frame of the next block (one period of constant latency, no
/// jitter). What to filter before this point (control surfaces, sync, learn) is the caller's.
///
/// The queue holds [`LIVE_MIDI_CAPACITY`] events and a track takes in 256 events per
/// segment (the legacy queue grew without a limit, on the audio thread). An event that does
/// not fit is dropped and counted in [`EngineShared::dropped_live_midi`].
///
/// [`send_delayed`](Self::send_delayed) schedules an event ahead (a strum, an arpeggio step):
/// it sounds a given number of frames after the frame it would have had, placed on that frame
/// by the audio side ([`crate::live_delay`]).
///
/// The sender is `Clone`: every clone feeds the same queue, so the typing keyboard, the note
/// preview and the hardware ports can each hold one, and
/// [`EngineHandle::live_midi_sender`] hands out a new clone on every call. The clones share
/// the queue's input end behind a short lock taken only by the sending threads (never by the
/// audio thread), so the queue itself stays single-producer and lock-free on the audio side.
#[derive(Clone)]
pub struct LiveMidiSender {
    queue: Arc<std::sync::Mutex<Producer<LiveItem>>>,
    shared: Arc<EngineShared>,
}

impl LiveMidiSender {
    /// Queues `event`; `false` when the queue is full (the event is dropped and counted).
    /// Never blocks.
    pub fn send(&mut self, event: LiveMidiEvent) -> bool {
        self.push(LiveItem::Now { event, epoch: 0 })
    }

    /// [`send`](Self::send) for an editor's audition (a preview key, a chord pad) aimed at a
    /// track of the project open when `epoch` was read
    /// ([`EngineShared::project_epoch`]). `false`, and nothing is queued, when the project
    /// changed since ([`EngineShared::begin_project`]); an event already queued when it changes
    /// is dropped by the audio thread, so a stale note never reaches a track that reuses the
    /// old id and is never counted as held. `epoch` 0 is not checked. Never blocks.
    ///
    /// An audition is never recorded (legacy: audition never enters MIDI recording): the
    /// event goes out on [`AUDITION_PORT`], which the recorder never takes.
    pub fn send_checked(&mut self, event: LiveMidiEvent, epoch: u64) -> bool {
        if self.stale(epoch) {
            return false;
        }
        let event = LiveMidiEvent {
            port: AUDITION_PORT,
            ..event
        };
        self.push(LiveItem::Now { event, epoch })
    }

    /// Queues `event` to sound `delay_frames` frames (at the engine's sample rate) after the
    /// frame [`send`](Self::send) would give it: events queued together keep their spacing to
    /// the frame, across blocks. `tag` groups events for
    /// [`cancel_delayed`](Self::cancel_delayed) (a pad, a chord). The engine holds at most
    /// [`crate::live_delay::DELAYED_LIVE_MIDI_CAPACITY`] pending events; one more is dropped and counted, except a
    /// note-off, which then plays at once. `false` when the queue is full. Never blocks.
    pub fn send_delayed(&mut self, event: LiveMidiEvent, delay_frames: u32, tag: u32) -> bool {
        self.push(LiveItem::Later {
            event,
            delay_frames,
            tag,
            epoch: 0,
        })
    }

    /// [`send_delayed`](Self::send_delayed) checked against the project epoch as
    /// [`send_checked`](Self::send_checked) is. Pending delayed events of every sender are
    /// dropped when the project changes.
    pub fn send_delayed_checked(
        &mut self,
        event: LiveMidiEvent,
        delay_frames: u32,
        tag: u32,
        epoch: u64,
    ) -> bool {
        if self.stale(epoch) {
            return false;
        }
        let event = LiveMidiEvent {
            port: AUDITION_PORT,
            ..event
        };
        self.push(LiveItem::Later {
            event,
            delay_frames,
            tag,
            epoch,
        })
    }

    /// Queues a note for lane `note.lane` of pattern `note.pattern`, placed at its time stamp's
    /// frame like [`send`](Self::send). It plays as the lane's preview note does
    /// ([`crate::protocol::Command::PatternLaneNote`]): the lane's sampler or synth voice, or
    /// its plug-in, whether the transport runs or not; a note-off ends the note its note-on
    /// started on that lane. It goes to the same track the preview command picks, and is never
    /// recorded. Checked against the project epoch as [`send_checked`](Self::send_checked)
    /// (`epoch` 0 is not checked). `false` when refused for a closed project or the queue is
    /// full ([`is_current`](Self::is_current) tells them apart). Never blocks.
    pub fn send_lane(&mut self, note: LiveLaneNote, epoch: u64) -> bool {
        if self.stale(epoch) {
            return false;
        }
        self.push(LiveItem::Lane { note, epoch })
    }

    /// The sound of a pattern lane card: a note-on
    /// of `key` at `velocity` (normalised, clamped to 1/127..=1) on lane `lane` of pattern
    /// `pattern`, ended [`LANE_PREVIEW_RELEASE_MS`] later by the engine. A sample that does
    /// not loop plays to its own end as a pattern note does; a looped or enveloped sample, a
    /// synth voice and a plug-in lane release then. Pressing the same note on the same lane
    /// again before the release moves it (no second note-off). Whether the transport runs or
    /// not; never recorded; checked against the project epoch as [`send_lane`](Self::send_lane).
    /// `false` when nothing was queued (closed project or full queue). Never blocks.
    pub fn preview_lane(
        &mut self,
        pattern: u8,
        lane: u32,
        key: u8,
        velocity: f32,
        epoch: u64,
    ) -> bool {
        let key = key.min(127);
        let velocity = if velocity.is_finite() {
            velocity.clamp(1.0 / 127.0, 1.0)
        } else {
            1.0
        };
        let on = LiveLaneNote {
            pattern,
            lane,
            body: EventBody::NoteOn {
                channel: 0,
                key,
                velocity,
                note_id: -1,
                tuning: 0.0,
            },
            host_time_ns: 0,
        };
        if self.stale(epoch) {
            return false;
        }
        let release = LiveItem::LaneRelease {
            key: (pattern, lane, 0, key),
            delay_ms: LANE_PREVIEW_RELEASE_MS,
            epoch,
        };
        // Both or neither, under one lock: a note-on without its release would hang.
        hyperion_rt::no_alloc::note_blocking_call();
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let queued = queue.free_slots() >= 2
            && queue.push(LiveItem::Lane { note: on, epoch }).is_ok()
            && queue.push(release).is_ok();
        drop(queue);
        if !queued {
            self.shared
                .dropped_live_midi
                .fetch_add(1, Ordering::Relaxed);
        }
        queued
    }

    /// `epoch` is the open project's (or 0, which is not checked): a checked send that
    /// returned `false` with a current epoch found the queue full; with a stale one it was
    /// refused for the closed project. Never blocks.
    pub fn is_current(&self, epoch: u64) -> bool {
        !self.stale(epoch)
    }

    /// `epoch` is checked and is not the current project epoch.
    fn stale(&self, epoch: u64) -> bool {
        epoch != 0 && epoch != self.shared.project_epoch()
    }

    /// Ends the pending delayed events of `tag` on `track`: its note-ons that have not sounded
    /// are dropped, its other events (note-offs) play at the start of the next block (legacy
    /// Chord Pads: a released pad's pending strum notes are dropped, sounding ones end).
    /// Events already sounding are not touched otherwise. `false` when the queue is full.
    pub fn cancel_delayed(&mut self, track: TrackId, tag: u32) -> bool {
        self.push(LiveItem::Cancel { track, tag })
    }

    fn push(&mut self, item: LiveItem) -> bool {
        // A sending thread's lock, never the audio thread's: flag it for the RT guard.
        hyperion_rt::no_alloc::note_blocking_call();
        // A sender that panicked mid-push leaves the producer whole (the push is one call),
        // so a poisoned lock is still usable.
        let queued = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(item)
            .is_ok();
        if !queued {
            self.shared
                .dropped_live_midi
                .fetch_add(1, Ordering::Relaxed);
        }
        queued
    }

    /// Keeps one incoming MIDI message in the retrospective record
    /// ([`EngineShared::keep_retro_midi`]). Call it once per message as it arrives, before
    /// [`send`](Self::send) fans it out to tracks; messages the ring does not keep (clock,
    /// SysEx) are ignored. Lock-free, allocation-free.
    pub fn keep_retro(&self, message: &[u8], host_time_ns: u64) {
        self.shared.keep_retro_midi(message, host_time_ns);
    }
}

impl core::fmt::Debug for LiveMidiSender {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LiveMidiSender").finish_non_exhaustive()
    }
}

/// Length of the fade-in after a dropout or a device discontinuity, in frames (legacy: 96).
pub const RECOVERY_FADE_FRAMES: usize = 96;

/// Output channels whose last sample the click guard remembers.
const GUARD_CHANNELS: usize = 8;

/// Default share of a callback period granted to out-of-process nodes.
pub const DEFAULT_DEADLINE_FRACTION: f64 = 0.7;

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000.0,
            max_block_frames: 4096,
            mode: ProcessMode::Realtime,
            command_capacity: 1024,
            telemetry_capacity: 1024,
        }
    }
}

/// Latest-value state published by the engine through atomics (read from any thread).
#[derive(Debug, Default)]
pub struct EngineShared {
    /// Playhead after the last block (timeline sample).
    pub playhead: AtomicI64,
    /// Pattern-mode cursor after the last block (samples from the active pattern's start;
    /// [`Telemetry::pattern_playhead`]).
    pub pattern_playhead: AtomicI64,
    /// [`PlayState`] as `u8` (0 stopped, 1 count-in, 2 playing).
    pub play_state: AtomicU8,
    /// Master block peak (L, R) of the last block.
    pub master_peak: [AtomicF32; 2],
    /// Master peak (L, R) with the Control Room meter release (~95 ms, whatever the block
    /// size): the exact block peak of the master feed, in front of any monitor gain.
    pub master_level: [AtomicF32; 2],
    /// Exact sample peak (L, R) of the last block as it left the engine for the device:
    /// master, cue mixes on the first output pair, previews and the click guard included.
    /// A mono output feeds both sides.
    pub output_peak: [AtomicF32; 2],
    /// RMS (L, R) of that same final output block.
    pub output_rms: [AtomicF32; 2],
    /// Peak with release (L, R) of the final output, for meters that poll slower than the
    /// audio blocks ([`OutputLevelTap`](crate::mixer::meter::OutputLevelTap)).
    pub output_level: [AtomicF32; 2],
    /// Highest sample peak of every device input channel since the last
    /// [`EngineHandle::take_input_peak`], whether or not anything records.
    pub input_peak: AtomicF32,
    /// [`SessionPlan::master_input_latency`] of the running session, in frames.
    pub master_input_latency: AtomicU32,
    /// Set by [`EngineShared::wake`]: the next block runs the session graph.
    wake: AtomicBool,
    /// Published by the audio thread: the session graph rested in the last block.
    idle: AtomicBool,
    /// Set by [`EngineShared::forget_held_notes`].
    forget_notes: AtomicBool,
    /// Projects ended by [`EngineShared::begin_project`]; the epoch is one more (never 0).
    projects_ended: AtomicU64,
    /// The audio thread drops its held meter levels at the next block
    /// ([`EngineHandle::reset_meters`]).
    meter_reset: AtomicBool,
    /// Main and Phones monitor routes: settings in, route availability out
    /// ([`EngineHandle::set_control_room`]).
    pub control_room: crate::control_room::ControlRoomShared,
    /// Reference A/B settings in, its meter out ([`EngineHandle::set_reference`]).
    pub reference: crate::reference::ReferenceShared,
    /// Load of the last block (processing time / block duration).
    pub load: AtomicF32,
    /// Device discontinuities reported by the backend.
    pub xruns: AtomicU64,
    /// Blocks that took longer than their real-time duration (late blocks: the block's
    /// processing time was over its budget, `frames / sample_rate`). Counted by the audio
    /// thread with one relaxed store per block; the same count travels in
    /// [`Telemetry::overruns`].
    pub overruns: AtomicU64,
    /// Worker threads the running plan's graph may use besides the audio thread
    /// ([`SessionPlan::worker_count`]); 0 = one thread.
    pub graph_workers: AtomicU32,
    /// Graph nodes the running plan processed so far (resets with each new plan; does not
    /// move while the graph rests).
    pub graph_nodes_processed: AtomicU64,
    /// Times a worker thread joined a block of the running plan (resets with each new plan).
    pub graph_helper_joins: AtomicU64,
    /// What ran the session graph in the latest block: [`wake_source`] bits, 0 while the
    /// graph rests. One relaxed store per block; read it to find what keeps a stopped project
    /// awake.
    pub wake_sources: AtomicU32,
    /// Blocks the engine could not render and faded to silence instead
    /// ([`Engine::process_dropout`]).
    pub dropouts: AtomicU64,
    /// Telemetry frames dropped because the UI did not drain the queue.
    pub dropped_telemetry: AtomicU64,
    /// Live MIDI events lost: the input queue was full when one was sent, or the inbox of
    /// its track was full for the segment (events of the Clip Stage and the loopers count
    /// too). Events for tracks that cannot play them are not counted.
    pub dropped_live_midi: AtomicU64,
    /// Starts of the transport that waited for streamed clips to load
    /// ([`PLAY_SOURCE_WAIT_SECONDS`]).
    pub play_waits: AtomicU64,
    /// Of [`play_waits`](Self::play_waits), the ones that started after the longest wait with
    /// a clip still not loaded (it underruns until its audio arrives).
    pub play_wait_timeouts: AtomicU64,
    /// Frames the last start of the transport waited (0: it started in the block of its
    /// Play).
    pub play_wait_frames: AtomicU64,
    /// Sounding pattern voices after the last block (every track's pattern player, layers
    /// and lane previews included; [`EngineHandle::active_voices`]). One relaxed store per
    /// block; 0 once every note has ended, so a test can tell a leaked voice.
    pub pattern_voices: AtomicU32,
    /// Blocks processed.
    pub blocks: AtomicU64,
    /// A preview voice is sounding (its fade-out included).
    pub audition_active: AtomicBool,
    /// Generation of the preview voice last started on the audio thread.
    pub audition_generation: AtomicU64,
    /// Read position of the sounding preview in its source, seconds as `f64` bits
    /// ([`EngineHandle::audition_position`]).
    pub audition_position: AtomicU64,
    /// Generation of the session plan the last processed block ran.
    pub session_generation: AtomicU64,
    /// A session sent by the control side ran in the last processed block
    /// ([`Telemetry::session_loaded`]).
    pub session_loaded: AtomicBool,
    /// Retrospective MIDI record: every incoming channel voice message, recording or not.
    retro_midi: RetroMidiRing,
    /// Transport facts of the last block for the retrospective record: playhead beat, tempo,
    /// `RETRO_*` flags and the block's host time.
    retro_beat: AtomicF64,
    retro_bpm: AtomicF32,
    retro_flags: AtomicU8,
    retro_host_ns: AtomicU64,
    /// The rest of the last block's [`Telemetry`] that no other atomic carries, so
    /// [`EngineHandle::poll`] can report the newest block even when the telemetry queue was
    /// full and dropped it (a UI that did not poll while stopped found only stale
    /// Stopped frames after a Play and stopped following a rolling transport).
    tel_play_pending: AtomicBool,
    tel_pattern_beats: AtomicF64,
    tel_tempo_bpm: AtomicF64,
    tel_recording: AtomicBool,
    tel_count_in: AtomicI64,
    tel_device_position: AtomicU64,
    tel_frames: AtomicU32,
    /// The audio thread took commands off the queue whose block has not been published yet
    /// ([`EngineHandle::pending_commands`] still counts them).
    applying: AtomicBool,
    /// Driver-reported output latency of the running stream, in frames
    /// ([`EngineHandle::set_output_latency`]).
    output_latency_frames: AtomicU32,
}

impl EngineShared {
    /// Makes the next block run the session graph even when the engine rests (idle gating:
    /// stopped, nothing active and the output silent for [`IDLE_AFTER_SECONDS`]). For changes
    /// that reach a processor without a [`Command`], such as a parameter moved in a plug-in
    /// editor: one pass lets a generator start. Any thread, lock-free.
    pub fn wake(&self) {
        self.wake.store(true, Ordering::Relaxed);
    }

    /// Forgets the live notes idle gating counts as held (a note-on whose note-off never
    /// came keeps the graph awake for good): call it when the set of MIDI inputs changes,
    /// such as a device unplugged in the middle of a note. A Stop while already stopped and
    /// an all-notes-off do the same. Any thread, lock-free.
    pub fn forget_held_notes(&self) {
        self.forget_notes.store(true, Ordering::Relaxed);
    }

    /// The token of the open project for checked live MIDI
    /// ([`LiveMidiSender::send_checked`]): read it when an editor picks its target track, send
    /// with it. Never 0. Any thread, lock-free.
    pub fn project_epoch(&self) -> u64 {
        self.projects_ended
            .load(Ordering::Acquire)
            .saturating_add(1)
    }

    /// Ends the open project for checked live MIDI: call it when a project is
    /// closed, opened or created, before its tracks are built. Checked events of the old
    /// epoch are refused from now on, the queued ones are dropped by the audio thread at its
    /// next block together with every pending delayed live event, and held live notes are
    /// forgotten; spare automation lanes bound in the old project are freed without a log
    /// entry. Returns the new epoch. Any thread, lock-free.
    pub fn begin_project(&self) -> u64 {
        self.projects_ended
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(2)
    }

    /// `true` when the session graph rested in the last block (idle gating). Any thread.
    pub fn is_idle(&self) -> bool {
        self.idle.load(Ordering::Relaxed)
    }

    /// See [`EngineHandle::reset_meters`].
    pub fn reset_meters(&self) {
        self.meter_reset.store(true, Ordering::Relaxed);
        // The device stopped: no monitor route reaches an output until the next block.
        self.control_room.device_stopped();
        let levels = [
            &self.master_peak,
            &self.master_level,
            &self.output_peak,
            &self.output_rms,
            &self.output_level,
        ];
        for slot in levels.into_iter().flatten() {
            slot.store(0.0, Ordering::Relaxed);
        }
    }

    /// Generation ([`SessionPlan::generation`]) of the plan the last processed block ran:
    /// tells the control side that a plan it sent has taken over (and the one before is on
    /// its way back as garbage).
    pub fn session_generation(&self) -> u64 {
        self.session_generation.load(Ordering::Acquire)
    }

    /// `false` until a session sent by the control side has run a block: before that the
    /// engine plays its built-in silent plan with its default tempo
    /// ([`Telemetry::session_loaded`]).
    pub fn session_loaded(&self) -> bool {
        self.session_loaded.load(Ordering::Acquire)
    }

    /// The retrospective MIDI record: the control thread
    /// reads it with [`RetroMidiRing::collect`] when the user captures.
    pub fn retro_midi(&self) -> &RetroMidiRing {
        &self.retro_midi
    }

    /// Keeps `message` in the retrospective MIDI record with the transport state of the last
    /// processed block (beat, tempo, playing / recording / looping). `host_time_ns` is the
    /// message's arrival on the backend's host clock (0: the last block's host time); the
    /// record's `wall_ms` is that time in milliseconds. Any thread, lock-free and
    /// allocation-free.
    pub fn keep_retro_midi(&self, message: &[u8], host_time_ns: u64) {
        let host = if host_time_ns == 0 {
            self.retro_host_ns.load(Ordering::Relaxed)
        } else {
            host_time_ns
        };
        #[allow(
            clippy::cast_precision_loss,
            reason = "milliseconds of a monotonic clock, far below 2^52"
        )]
        let wall_ms = host as f64 * 1e-6;
        self.retro_midi.push(
            message,
            wall_ms,
            self.retro_beat.load(Ordering::Relaxed),
            self.retro_bpm.load(Ordering::Relaxed),
            self.retro_flags.load(Ordering::Relaxed),
        );
    }

    /// Driver-reported output latency of the running stream, in frames (0 until set).
    pub fn output_latency_frames(&self) -> u32 {
        self.output_latency_frames.load(Ordering::Relaxed)
    }

    /// Current play state.
    pub fn play_state(&self) -> PlayState {
        match self.play_state.load(Ordering::Relaxed) {
            1 => PlayState::CountIn,
            2 => PlayState::Playing,
            _ => PlayState::Stopped,
        }
    }

    /// The last block's [`Telemetry`] from the atomics, as block `block_index` (read
    /// [`blocks`](Self::blocks) with `Acquire` first). A field may already be from a newer
    /// block; the next read catches up.
    fn telemetry(&self, block_index: u64) -> Telemetry {
        let r = Ordering::Relaxed;
        Telemetry {
            block_index,
            device_position: self.tel_device_position.load(r),
            host_time_ns: self.retro_host_ns.load(r),
            frames: self.tel_frames.load(r),
            play_state: self.play_state(),
            play_pending: self.tel_play_pending.load(r),
            playhead: self.playhead.load(r),
            playhead_beats: self.retro_beat.load(r),
            pattern_playhead: self.pattern_playhead.load(r),
            pattern_playhead_beats: self.tel_pattern_beats.load(r),
            tempo_bpm: self.tel_tempo_bpm.load(r),
            recording: self.tel_recording.load(r),
            count_in_remaining: self.tel_count_in.load(r),
            master_peak: [self.master_peak[0].load(r), self.master_peak[1].load(r)],
            load: self.load.load(r),
            xruns: self.xruns.load(r),
            overruns: self.overruns.load(r),
            session_generation: self.session_generation.load(r),
            session_loaded: self.session_loaded.load(r),
        }
    }
}

fn play_state_code(state: PlayState) -> u8 {
    match state {
        PlayState::Stopped => 0,
        PlayState::CountIn => 1,
        PlayState::Playing => 2,
    }
}

/// The real-time engine. Owned by the audio (or offline render) thread.
#[derive(Debug)]
pub struct Engine {
    config: EngineConfig,
    transport: Transport,
    tempo: Box<TempoMap>,
    session: Box<SessionPlan>,
    /// A [`Command::SetSession`] was applied (the built-in silent plan is gone).
    session_loaded: bool,
    recorder: Option<Box<RecorderRt>>,
    commands: Consumer<Command>,
    telemetry: Producer<Telemetry>,
    garbage: Producer<Garbage>,
    shared: Arc<EngineShared>,
    master: AudioBuffer,
    master_gain: f32,
    /// Master mute and balance ([`Command::SetMasterMute`], [`Command::SetMasterPan`]).
    master_mute: bool,
    master_pan: f32,
    /// Ramps the master mute and balance per block.
    master_shape: crate::mixer::LegacyStereoGainRamp,
    /// Project power ([`Command::SetProjectActive`]): off, nothing is processed.
    project_active: bool,
    /// Smooths the master output over a loop wrap.
    loop_bridge: LoopBridge,
    /// Level tap on the final output block.
    output_tap: crate::mixer::meter::OutputLevelTap,
    /// Control Room meter on the master feed.
    room_meter: crate::mixer::meter::BlockPeakMeter,
    /// Main and Phones routes from the master to the device outputs.
    control_room: crate::control_room::ControlRoom,
    /// The reference A/B at the Control Room input (real-time engines only).
    reference: crate::reference::ReferenceRt,
    metronome_enabled: bool,
    metronome_gain: f32,
    /// [`Command::SetMetronomeAccent`]: `false` in free time, every click is a plain beat.
    metronome_accent_bars: bool,
    /// The running loopback measure ([`crate::loopback`]).
    loopback: Option<Box<LoopbackProbe>>,
    /// Gain of the normal output: ramps to 0 while a loopback measure runs, then back to 1.
    loopback_gain: f32,
    /// The last block recorded (a loopback measure is refused then).
    block_recorded: bool,
    /// Idle gating: when the session graph rests.
    idle: IdleGate,
    /// Pattern mode: the pattern that plays, its selection loop and its cursor (samples from
    /// the pattern start; pattern beat 0 is map beat 0).
    active_pattern: u8,
    pattern_loop: Option<PatternLoop>,
    pattern_cursor: i64,
    /// Fraction of the callback period granted to out-of-process nodes.
    deadline_fraction: f64,
    /// Frames a Play has been waiting for the streamed clips under the playhead (`None`: no
    /// Play is waiting).
    play_wait: Option<u32>,
    /// Frames of the segment a Play would render first (the device block, at most
    /// `max_block_frames`).
    first_frames: u32,
    /// Host time of the current callback (`TransportInfo::host_time_ns` of its segments).
    block_host_ns: u64,
    /// Absolute deadline of the current callback, 0 for none.
    block_deadline_ns: u64,
    block_index: u64,
    continuous_frames: u64,
    xruns: u64,
    overruns: u64,
    dropouts: u64,
    /// Last sample written to each of the first [`GUARD_CHANNELS`] output channels.
    last_output: [f32; GUARD_CHANNELS],
    /// The next rendered block fades in (it follows a dropout or a device discontinuity).
    recovery_fade: bool,
    /// The preview voice, and the one it replaced while that fades out.
    audition: Option<Box<AuditionVoice>>,
    audition_outgoing: Option<Box<AuditionVoice>>,
    /// The input mixer in front of the recorder and of input monitoring.
    input_mixer: Option<Box<InputMixerRt>>,
    /// Retrospective audio record of the first two device inputs (off: `None`).
    retro_audio: Option<Arc<RetroAudioRing>>,
    /// The live voice input ([`EngineHandle::set_voice_input`]; off: `None`).
    voice_input: Option<Arc<RetroAudioRing>>,
    /// History of the final stereo output, for the spectrum analyser (off: `None`).
    output_history: Option<Arc<RetroAudioRing>>,
    /// The shared input capture (Hum to MIDI, Beatbox to Drums, the studio recorder).
    capture: CaptureTap,
    /// The development capture of the device output ([`crate::output_capture`]).
    output_capture: crate::output_capture::Tap,
    /// The master loudness meter (real-time engines only).
    loudness: Option<Box<crate::loudness::LoudnessRt>>,
    /// MIDI clock out: the clock generator and its queue to the MIDI output thread.
    sync_clock: Option<Box<SyncClockOut>>,
    /// The Translation Check monitor on the main output (real-time engines only).
    translation_check: Option<Box<TranslationCheck>>,
    /// A segment of the current callback rolled the arrangement / ran the count-in (what the
    /// capture tap is told about the callback).
    block_rolled: bool,
    block_counting: bool,
    /// Timeline frame that the callback's first frame stands for, taken from the callback's
    /// first rolling segment: its start minus its offset in the callback. A count-in that ends
    /// inside the callback puts it before the start beat, so the capture tap lines the
    /// callback's input up with the arrangement (legacy count-ins end on a callback boundary).
    block_roll_origin: Option<i64>,
    /// The Clip Stage session player.
    stage: Option<Box<StageRt>>,
    /// The live loopers.
    loopers: LooperBank,
    /// Live MIDI input and the events of the current device block: (frame, track, event).
    live_midi: Consumer<LiveItem>,
    live_block: Vec<(u32, TrackId, EventBody)>,
    /// Live pattern lane notes of the current device block: (frame, pattern, lane, event).
    live_lanes: Vec<(u32, u8, u32, EventBody)>,
    /// Delayed live events not due yet.
    live_delayed: DelayedLiveMidi,
    /// Timed releases of lane preview notes ([`LiveMidiSender::preview_lane`]).
    lane_releases: LaneReleases,
    /// The project epoch the audio thread last saw ([`EngineShared::project_epoch`]).
    live_epoch: u64,
    /// Host time of the previous block's start (0: none yet).
    live_last_ns: u64,
    /// The plan holds live events of the segment processed last.
    live_in_plan: bool,
}

/// The highest sample magnitude over the first `frames` frames of every channel of `input`.
/// Real-time safe.
fn input_block_peak(input: &AudioView<'_>, frames: usize) -> f32 {
    (0..input.num_channels())
        .flat_map(|ch| input.channel(ch).iter().take(frames))
        .fold(0.0f32, |peak, s| peak.max(s.abs()))
}

/// The control side of a loopback measure.
#[derive(Debug)]
enum LoopbackSlot {
    Idle,
    Measuring,
    Returned(Box<LoopbackProbe>),
}

/// Control-side handle: sends commands, receives telemetry and frees returned objects.
///
/// Threading contract: processor `prepare` and `release`, and the drop of hosted plugins,
/// run on the main (control) thread — VST3 `setupProcessing`/`setActive`/`terminate` require it.
/// [`SessionCompiler::compile`](crate::SessionCompiler::compile) prepares new inserts, and the
/// plans, inserts and other objects the engine hands back are dropped (and released) when this
/// handle collects garbage. Keep the handle and the compiler on the main thread; do not move
/// compilation or garbage collection to a worker thread.
#[derive(Debug)]
pub struct EngineHandle {
    commands: Producer<Command>,
    telemetry: Consumer<Telemetry>,
    garbage: Consumer<Garbage>,
    shared: Arc<EngineShared>,
    sample_rate: f64,
    max_block_frames: u32,
    latest: Option<Telemetry>,
    live_midi: LiveMidiSender,
    loopers: LooperControl,
    /// The control side's reference to the retrospective audio record.
    retro_audio: Option<Arc<RetroAudioRing>>,
    /// The control side's reference to the live voice input.
    voice_input: Option<Arc<RetroAudioRing>>,
    /// The device inputs the retrospective audio record keeps ([`Self::set_retro_audio_inputs`]).
    retro_inputs: (u16, Option<u16>),
    /// The control side's reference to the output history.
    output_history: Option<Arc<RetroAudioRing>>,
    /// Monitoring switches of the capture tap.
    capture_monitor: Arc<CaptureMonitor>,
    /// The control side of the master loudness meter.
    master_loudness: Arc<crate::loudness::MasterLoudness>,
    /// The engine processes in real time (a device engine, not an offline render).
    realtime: bool,
    /// The Translation Check control, once the monitor was created.
    translation_check: Option<TranslationCheckControl>,
    /// A monitor that did not fit into the full command queue yet.
    translation_pending: Option<Box<TranslationCheck>>,
    /// Where the loopback measure stands on the control side.
    loopback: LoopbackSlot,
    /// The development capture of the device output; its writer thread ends with the handle.
    #[cfg_attr(
        not(any(debug_assertions, test, feature = "output-capture")),
        allow(dead_code, reason = "empty and unread in builds without the capture")
    )]
    output_capture: crate::output_capture::Owner,
}

impl EngineHandle {
    /// The Translation Check control:
    /// [`set_profile`](TranslationCheckControl::set_profile) picks the playback system the
    /// main output simulates (phone, laptop, earbuds, car, club, mono; `Off` plays the mix
    /// as it is), [`processed_blocks`](TranslationCheckControl::processed_blocks) counts the
    /// blocks it changed.
    ///
    /// The first call creates the monitor, prepares it for the engine's sample rate on this
    /// thread (the first time at a rate it measures its level match, a few seconds of
    /// filtered noise) and installs it; later calls return clones of the same control. The
    /// monitor runs in the device callback after everything else that writes the main output
    /// pair, and only in a [`ProcessMode::Realtime`] engine: offline render, export, bounce
    /// and freeze never pass through it (their engines are offline). If the command queue is
    /// full, the monitor goes in with the next [`send`](Self::send) or
    /// [`collect_garbage`](Self::collect_garbage).
    pub fn translation_check(&mut self) -> TranslationCheckControl {
        if let Some(control) = &self.translation_check {
            return control.clone();
        }
        let (mut monitor, control) = TranslationCheck::new();
        if self.realtime {
            monitor.prepare(self.sample_rate);
            self.translation_pending = Some(Box::new(monitor));
            self.collect_garbage();
        }
        self.translation_check = Some(control.clone());
        control
    }

    /// A sender into the live MIDI queue (see [`LiveMidiSender`]). Every call returns a new
    /// clone feeding the same queue, so any number of inputs (typing keyboard, preview,
    /// hardware ports) can be wired, and again after the engine is replaced.
    pub fn live_midi_sender(&self) -> LiveMidiSender {
        self.live_midi.clone()
    }

    /// The sound of a pattern lane card: [`LiveMidiSender::preview_lane`] for the open
    /// project (lane `lane` by index in pattern `pattern`, `velocity` 1..=127). `false` when
    /// nothing was queued. Never blocks the audio thread.
    pub fn preview_pattern_lane(&mut self, pattern: u8, lane: u32, key: u8, velocity: u8) -> bool {
        let epoch = self.shared.project_epoch();
        self.live_midi
            .preview_lane(pattern, lane, key, f32::from(velocity) / 127.0, epoch)
    }

    /// Older name of [`live_midi_sender`](Self::live_midi_sender), kept for its callers:
    /// always `Some`, on every call.
    #[allow(
        clippy::unnecessary_wraps,
        reason = "the Option stays for callers written when the sender was one-shot"
    )]
    pub fn take_live_midi_sender(&mut self) -> Option<LiveMidiSender> {
        Some(self.live_midi_sender())
    }
}

impl Engine {
    /// Creates an engine and its handle. Allocates every buffer the engine will use; call off the
    /// audio thread.
    pub fn new(config: EngineConfig) -> (Self, EngineHandle) {
        let sample_rate = if config.sample_rate.is_finite() && config.sample_rate > 0.0 {
            config.sample_rate
        } else {
            48_000.0
        };
        let config = EngineConfig {
            sample_rate,
            max_block_frames: config.max_block_frames.max(1),
            command_capacity: config.command_capacity.max(1),
            telemetry_capacity: config.telemetry_capacity.max(1),
            ..config
        };
        let (cmd_tx, cmd_rx) = spsc::channel(config.command_capacity);
        let (tel_tx, tel_rx) = spsc::channel(config.telemetry_capacity);
        // Each command returns at most one object; twice the command capacity plus slack means
        // the engine never has to hold garbage back while the handle drains on every send.
        let (gc_tx, gc_rx) = spsc::channel(config.command_capacity * 2 + 16);
        let (live_tx, live_rx) = spsc::channel(LIVE_MIDI_CAPACITY);
        let shared = Arc::new(EngineShared::default());
        let master = AudioBuffer::new(2, config.max_block_frames as usize);
        let tempo = TempoMap::constant(sample_rate, DEFAULT_BPM, TimeSignature::COMMON);
        let session = SessionPlan::silent(&PlanConfig::for_engine(&config), &tempo);
        let looper_view = LooperView::new();
        let capture_monitor = Arc::new(CaptureMonitor::default());
        let master_loudness = Arc::new(crate::loudness::MasterLoudness::default());
        let (output_capture, output_capture_owner) =
            crate::output_capture::for_engine(config.mode == ProcessMode::Realtime, sample_rate);
        let engine = Self {
            transport: Transport::new(),
            tempo: Box::new(tempo),
            session,
            session_loaded: false,
            recorder: None,
            commands: cmd_rx,
            telemetry: tel_tx,
            garbage: gc_tx,
            shared: Arc::clone(&shared),
            master,
            master_gain: 1.0,
            master_mute: false,
            master_pan: 0.0,
            master_shape: crate::mixer::LegacyStereoGainRamp::new(),
            project_active: true,
            loop_bridge: LoopBridge::default(),
            output_tap: crate::mixer::meter::OutputLevelTap::new(sample_rate),
            room_meter: crate::mixer::meter::BlockPeakMeter::control_room(sample_rate),
            control_room: crate::control_room::ControlRoom::new(sample_rate),
            reference: crate::reference::ReferenceRt::new(
                sample_rate,
                config.max_block_frames as usize,
            ),
            metronome_enabled: false,
            metronome_gain: 1.0,
            metronome_accent_bars: true,
            loopback: None,
            loopback_gain: 1.0,
            block_recorded: false,
            idle: IdleGate::default(),
            active_pattern: 0,
            pattern_loop: None,
            pattern_cursor: 0,
            deadline_fraction: DEFAULT_DEADLINE_FRACTION,
            play_wait: None,
            first_frames: 0,
            block_host_ns: 0,
            block_deadline_ns: 0,
            block_index: 0,
            continuous_frames: 0,
            xruns: 0,
            dropouts: 0,
            last_output: [0.0; GUARD_CHANNELS],
            recovery_fade: false,
            audition: None,
            audition_outgoing: None,
            input_mixer: None,
            retro_audio: None,
            voice_input: None,
            output_history: None,
            capture: CaptureTap::new(Arc::clone(&capture_monitor)),
            output_capture,
            loudness: (config.mode == ProcessMode::Realtime).then(|| {
                Box::new(crate::loudness::LoudnessRt::new(
                    sample_rate,
                    Arc::clone(&master_loudness),
                ))
            }),
            sync_clock: None,
            translation_check: None,
            block_rolled: false,
            block_counting: false,
            block_roll_origin: None,
            stage: None,
            loopers: LooperBank::new(config.max_block_frames as usize, &looper_view),
            live_midi: live_rx,
            live_block: Vec::with_capacity(LIVE_MIDI_CAPACITY),
            live_lanes: Vec::with_capacity(LIVE_MIDI_CAPACITY),
            live_delayed: DelayedLiveMidi::new(),
            lane_releases: LaneReleases::new(),
            live_epoch: 1,
            live_last_ns: 0,
            live_in_plan: false,
            overruns: 0,
            config,
        };
        let handle = EngineHandle {
            commands: cmd_tx,
            telemetry: tel_rx,
            garbage: gc_rx,
            live_midi: LiveMidiSender {
                queue: Arc::new(std::sync::Mutex::new(live_tx)),
                shared: Arc::clone(&shared),
            },
            shared,
            sample_rate,
            max_block_frames: engine.config.max_block_frames,
            latest: None,
            loopers: LooperControl::new(&looper_view),
            retro_audio: None,
            voice_input: None,
            retro_inputs: (0, Some(1)),
            output_history: None,
            capture_monitor,
            master_loudness,
            realtime: engine.config.mode == ProcessMode::Realtime,
            translation_check: None,
            translation_pending: None,
            loopback: LoopbackSlot::Idle,
            output_capture: output_capture_owner,
        };
        (engine, handle)
    }

    /// Attaches the audio-thread half of a recorder (see [`crate::record`]) before the engine is
    /// handed to the audio thread; returns the previous one. Once the engine runs, use
    /// [`Command::SetRecorder`] instead.
    pub fn set_recorder(&mut self, recorder: Option<RecorderRt>) -> Option<RecorderRt> {
        core::mem::replace(&mut self.recorder, recorder.map(Box::new)).map(|r| *r)
    }

    /// Engine configuration.
    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    /// Transport (read-only view; the engine thread owns it).
    pub fn transport(&self) -> &Transport {
        &self.transport
    }

    /// Current tempo map.
    pub fn tempo_map(&self) -> &TempoMap {
        &self.tempo
    }

    /// The running session plan.
    pub fn session(&self) -> &SessionPlan {
        &self.session
    }

    /// Ends the engine and gives its session plan back (an offline render returns the plan
    /// to its caller, who decides on which thread the plan and its processors are dropped).
    pub fn into_session(self) -> Box<SessionPlan> {
        self.session
    }

    /// The running session plan, mutably (offline render waits for its sources between
    /// blocks).
    pub(crate) fn session_mut(&mut self) -> &mut SessionPlan {
        &mut self.session
    }

    /// Sets the share of a callback period after which out-of-process nodes stop waiting
    /// ([`TransportInfo::deadline_ns`](hyperion_core::TransportInfo)): the deadline
    /// is the callback's host time plus this fraction of its duration, the same for every
    /// sub-block and node of the callback. Clamped to `0.05..=1`; the default is
    /// [`DEFAULT_DEADLINE_FRACTION`]. Call before the engine moves to the audio thread.
    pub fn set_deadline_fraction(&mut self, fraction: f64) {
        self.deadline_fraction = if fraction.is_finite() {
            fraction.clamp(0.05, 1.0)
        } else {
            DEFAULT_DEADLINE_FRACTION
        };
    }

    /// The fraction set with [`set_deadline_fraction`](Self::set_deadline_fraction).
    pub fn deadline_fraction(&self) -> f64 {
        self.deadline_fraction
    }

    /// Fills a device block the engine cannot render (the legacy callback's dropout path: the
    /// engine was not available in time, a sandboxed node missed its deadline, the device
    /// asked for more frames than the host can hand over). Instead of silence or stale audio,
    /// every channel ramps linearly from its last rendered sample to zero over the block, and
    /// the next rendered block fades in over [`RECOVERY_FADE_FRAMES`] frames, so neither edge
    /// clicks. The transport does not advance; the block is counted in
    /// [`EngineShared::dropouts`]. An attached capture session counts the callback as missed;
    /// its monitored input is not heard (the device input is not passed here). Real-time safe.
    pub fn process_dropout(&mut self, mut output: AudioViewMut<'_>) {
        self.dropout(AudioView::empty(), output.reborrow());
        let frames = output.frames();
        self.output_capture.push(&output.as_view(), frames);
    }

    /// Attaches a development capture of the device output
    /// ([`output_capture::start`](crate::output_capture::start)) before the engine is handed to
    /// the audio thread; returns the previous one. Keep the other half alive while the engine
    /// runs. An engine created with [`OUTPUT_CAPTURE_ENV`](crate::output_capture::OUTPUT_CAPTURE_ENV)
    /// set already has one.
    #[cfg(any(debug_assertions, test, feature = "output-capture"))]
    pub fn attach_output_capture(
        &mut self,
        capture: Option<crate::output_capture::OutputCaptureRt>,
    ) -> Option<crate::output_capture::OutputCaptureRt> {
        self.output_capture.attach(capture)
    }

    /// [`process_dropout`](Self::process_dropout) with the callback's device input, for the
    /// capture tap.
    fn dropout(&mut self, input: AudioView<'_>, mut output: AudioViewMut<'_>) {
        let frames = output.frames();
        if frames > 0 {
            #[allow(clippy::cast_precision_loss, reason = "block lengths are small")]
            let step = 1.0 / frames as f32;
            for (ch, samples) in output.channels_mut().enumerate() {
                let start = self.last_output.get(ch).copied().unwrap_or(0.0);
                for (i, s) in samples.iter_mut().enumerate() {
                    #[allow(clippy::cast_precision_loss, reason = "block lengths are small")]
                    let position = (i + 1) as f32 * step;
                    *s = start * (1.0 - position);
                }
            }
        }
        self.last_output = [0.0; GUARD_CHANNELS];
        self.recovery_fade = true;
        if let Some(recorder) = self.recorder.as_mut() {
            recorder.note_dropout();
        }
        self.dropouts += 1;
        self.shared.dropouts.store(self.dropouts, Ordering::Relaxed);
        // The arrangement stood still: a capture following it must not record this callback.
        let block = CaptureBlock {
            playhead: self.transport.position(),
            rolling: false,
            counting_in: false,
            sample_rate: self.config.sample_rate,
            rendered: false,
        };
        self.capture.process(&input, &mut output, &block);
    }

    /// Processes one device block: applies queued commands, renders `frames` frames into
    /// `output` (every channel written) and publishes telemetry. `input` is the captured device
    /// input (may be empty). Real-time safe.
    pub fn run_device_block(
        &mut self,
        frames: u32,
        input: AudioView<'_>,
        mut output: AudioViewMut<'_>,
        time: StreamTime,
    ) {
        self.render_block(frames, input, output.reborrow(), time);
        // The development capture takes the block exactly as the device gets it.
        self.output_capture.push(&output.as_view(), frames as usize);
    }

    /// [`run_device_block`](Self::run_device_block) without the development capture.
    fn render_block(
        &mut self,
        frames: u32,
        input: AudioView<'_>,
        mut output: AudioViewMut<'_>,
        time: StreamTime,
    ) {
        let _denormals = DenormalGuard::new();
        let started = Instant::now();
        if time.discontinuity {
            self.xruns += 1;
        }
        // The device's input level, for a meter that is read whenever the device runs.
        let input_peak = input_block_peak(&input, frames as usize);
        if input_peak > 0.0 {
            self.shared
                .input_peak
                .fetch_max(input_peak, Ordering::Relaxed);
        }
        self.first_frames = frames.min(self.config.max_block_frames);
        self.continue_play_wait(frames);
        self.drain_commands();
        if self.shared.meter_reset.swap(false, Ordering::Relaxed) {
            // The stream stopped and came back: no meter releases a level from before.
            self.output_tap.clear();
            self.room_meter.reset();
            self.session.reset_meters();
            // Nor does a loop wrap bridge from a frame of the old stream.
            self.loop_bridge.reset();
            // The clock out starts its run and time base afresh on the new stream.
            if let Some(clock) = self.sync_clock.as_deref_mut() {
                clock.reset();
            }
        }
        if !self.project_active {
            self.power_off(output, &time);
            // The app still reads the transport (and the blocks going by) while it is off.
            self.block_index += 1;
            self.continuous_frames += u64::from(frames);
            self.publish(frames, time, false, [0.0; 2], 0.0);
            return;
        }
        if let Some(recorder) = self.recorder.as_mut() {
            recorder.begin_block(time.sample_position, time.discontinuity);
        }
        // A new project: the old one's pending delayed events and held notes go with it.
        let epoch = self.shared.project_epoch();
        if epoch != self.live_epoch {
            self.live_epoch = epoch;
            self.live_delayed.clear();
            self.lane_releases.clear();
            self.idle.held = 0;
            // Nor does a spare lane write its pass into a track that reuses its id.
            self.session.forget_spares();
        }
        self.collect_live_midi(frames, &time);
        if self.shared.forget_notes.swap(false, Ordering::Relaxed) {
            self.idle.held = 0;
        }
        for (_, _, body) in &self.live_block {
            self.idle.count_note(body);
        }
        for (_, _, _, body) in &self.live_lanes {
            self.idle.count_note(body);
        }

        if frames as usize > output.frames() {
            // The device asked for more frames than it gave room for: the block cannot be
            // rendered whole. Fade it out instead of leaving part of it stale or hard-silent
            // (legacy: a device block larger than the prepared render buffer is a dropout).
            let input = if input.frames() >= output.frames() {
                input
            } else {
                AudioView::empty()
            };
            self.dropout(input, output);
            return;
        }
        let input = if input.frames() >= frames as usize {
            input
        } else {
            AudioView::empty()
        };
        // The retrospective record keeps the raw device input of its picked inputs (the armed
        // track's, else the first two), whether anything records.
        if let Some(ring) = self.retro_audio.as_deref() {
            ring.write_picked(
                |index| input.get_channel(index),
                frames as usize,
                self.config.sample_rate,
            );
        }
        // The live voice input: the same kind of ring, short, read off the audio thread.
        if let Some(ring) = self.voice_input.as_deref() {
            ring.write_picked(
                |index| input.get_channel(index),
                frames as usize,
                self.config.sample_rate,
            );
        }
        // One deadline per callback, however the block is split below. Offline renders and
        // backends without a host clock (host time 0) get none.
        self.block_host_ns = time.host_time_ns;
        self.block_deadline_ns =
            if self.config.mode == ProcessMode::Realtime && time.host_time_ns != 0 {
                let period_ns = f64::from(frames) / self.config.sample_rate * 1e9;
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "a positive fraction of a block duration in nanoseconds"
                )]
                let budget = (period_ns * self.deadline_fraction) as u64;
                time.host_time_ns.saturating_add(budget).max(1)
            } else {
                0
            };
        let mut recording = false;
        let mut peak = [0.0f32; 2];
        let mut done = 0u32;
        let playhead = self.transport.position();
        self.block_rolled = false;
        self.block_counting = false;
        self.block_roll_origin = None;
        while done < frames {
            let n = (frames - done).min(self.config.max_block_frames);
            let range = done as usize..(done + n) as usize;
            let chunk_in = if input.is_empty() {
                input
            } else {
                input.slice(range.clone())
            };
            let chunk_out = output.slice_mut(range);
            let (rec, chunk_peak) = self.render_chunk(done, n, chunk_in, chunk_out);
            recording |= rec;
            peak[0] = peak[0].max(chunk_peak[0]);
            peak[1] = peak[1].max(chunk_peak[1]);
            done += n;
        }
        // The shared capture records the raw device input against the arrangement and adds
        // the monitored input (and its own click) to the device output the monitor routes
        // wrote, once per callback.
        {
            let mut device_out = output.slice_mut(0..frames as usize);
            let block = CaptureBlock {
                playhead: self.block_roll_origin.unwrap_or(playhead),
                rolling: self.block_rolled,
                counting_in: self.block_counting,
                sample_rate: self.config.sample_rate,
                rendered: true,
            };
            self.capture.process(&input, &mut device_out, &block);
        }
        // MIDI clock out follows what the transport just played (once per callback).
        if let Some(clock) = self.sync_clock.as_deref_mut() {
            let facts = ClockFacts {
                playing: self.transport.play_state() == PlayState::Playing,
                free_running: false,
                start_sample: playhead,
                frames,
                seek_revision: self.transport.discontinuity_revision(),
            };
            let latency = self.shared.output_latency_frames();
            clock.process_block(&facts, &self.tempo, time.host_time_ns, latency);
        }
        // Looper layers for the control thread leave while the return queue has room (one
        // place stays free for the next command).
        while self.garbage.free_slots() > 1 {
            let Some((looper, finished, layer)) = self.loopers.pop_outgoing() else {
                break;
            };
            self.give_back(Garbage::LoopLayer {
                looper: u8::try_from(looper).unwrap_or(u8::MAX),
                finished,
                layer,
            });
        }
        self.retire_audition();
        // Click guard: the first block after a dropout or a device discontinuity fades in.
        if self.config.mode == ProcessMode::Realtime && frames > 0 {
            if self.recovery_fade || time.discontinuity {
                let fade = (frames as usize).min(RECOVERY_FADE_FRAMES);
                #[allow(clippy::cast_precision_loss, reason = "at most 96 frames")]
                let step = 1.0 / fade as f32;
                for samples in output.channels_mut() {
                    for (i, s) in samples.iter_mut().take(fade).enumerate() {
                        #[allow(clippy::cast_precision_loss, reason = "at most 96 frames")]
                        let gain = i as f32 * step;
                        *s *= gain;
                    }
                }
                self.recovery_fade = false;
            }
            let last = frames as usize - 1;
            for (ch, samples) in output.channels_mut().enumerate().take(GUARD_CHANNELS) {
                if let (Some(slot), Some(s)) = (self.last_output.get_mut(ch), samples.get(last)) {
                    *slot = *s;
                }
            }
        }
        // Frames beyond `frames` (if the view is larger) are silenced.
        if output.frames() > frames as usize {
            output.slice_mut(frames as usize..output.frames()).clear();
        }
        // The output history (spectrum analyser) keeps the same final block.
        if let Some(ring) = self.output_history.as_deref() {
            write_history(
                ring,
                &output.as_view(),
                frames as usize,
                self.config.sample_rate,
            );
        }
        // Output level tap: the block exactly as it leaves for the device.
        let levels = self
            .output_tap
            .measure(&output.as_view().slice(0..frames as usize));
        // Idle gating: the block as it leaves on every output (Main, Phones, cue outputs) and
        // the master before the routes; silence for long enough rests the graph.
        if self.config.mode == ProcessMode::Realtime {
            let loud = peak.iter().any(|p| *p > IDLE_SILENCE)
                || output_peak(&output.as_view(), frames as usize) > IDLE_SILENCE;
            let limit = idle_frames(self.config.sample_rate);
            if loud {
                self.idle.sources |= wake_source::LOUD;
            }
            if self.idle.settle(loud, frames, limit) {
                // Falling asleep: the meters drop to zero instead of holding their last value.
                self.session.reset_meters();
            }
            self.shared.idle.store(self.idle.asleep, Ordering::Relaxed);
            let sources = core::mem::take(&mut self.idle.sources);
            self.shared.wake_sources.store(
                if self.idle.asleep { 0 } else { sources },
                Ordering::Relaxed,
            );
        }
        let room = self.room_meter.push(peak, frames);
        let published = [
            (&self.shared.master_level, room),
            (&self.shared.output_peak, levels.peak),
            (&self.shared.output_rms, levels.rms),
            (&self.shared.output_level, levels.level),
        ];
        for (slots, values) in published {
            for (slot, value) in slots.iter().zip(values) {
                slot.store(value, Ordering::Relaxed);
            }
        }
        // Translation Check (1.x: after the render, before the device):
        // monitoring only, on the main output pair, last of all, so the output history and
        // the level tap above see the mix as it is; offline engines never run it.
        if self.config.mode == ProcessMode::Realtime
            && let Some(monitor) = self.translation_check.as_deref_mut()
        {
            let mut main = output.slice_mut(0..frames as usize);
            let mut channels = main.channels_mut();
            match (channels.next(), channels.next()) {
                (Some(left), Some(right)) => monitor.process(&mut [left, right]),
                (Some(mono), None) => monitor.process(&mut [mono]),
                _ => {}
            }
        }

        self.loopback_stage(&input, &mut output, frames as usize, recording);
        self.block_recorded = recording;
        self.shared
            .master_input_latency
            .store(self.session.master_input_latency(), Ordering::Relaxed);
        self.block_index += 1;
        self.continuous_frames += u64::from(frames);
        let elapsed = started.elapsed().as_secs_f64();
        let duration = f64::from(frames.max(1)) / self.config.sample_rate;
        #[allow(
            clippy::cast_possible_truncation,
            reason = "load is a display value; f32 precision is plenty"
        )]
        let load = (elapsed / duration) as f32;
        if self.config.mode == ProcessMode::Realtime && load > 1.0 {
            self.overruns += 1;
        }
        self.publish(frames, time, recording, peak, load);
    }

    /// Hands finished preview voices back.
    fn retire_audition(&mut self) {
        // A finished voice leaves through the garbage queue; with the queue full it waits.
        if self.audition.as_ref().is_some_and(|v| v.is_finished())
            && self.garbage.free_slots() > 0
            && let Some(voice) = self.audition.take()
        {
            // The status keeps the last position the voice reached (the publish after this
            // block no longer sees a voice).
            self.shared
                .audition_position
                .store(voice.position_seconds().to_bits(), Ordering::Relaxed);
            self.give_back(Garbage::Audition(voice));
        }
        if self
            .audition_outgoing
            .as_ref()
            .is_some_and(|v| v.is_finished())
            && self.garbage.free_slots() > 0
            && let Some(voice) = self.audition_outgoing.take()
        {
            self.give_back(Garbage::Audition(voice));
        }
    }

    fn drain_commands(&mut self) {
        // Marked before the first pop: a handle that sees the queue emptied also sees this,
        // until the block that applied the commands is published.
        if self.commands.peek().is_some() {
            self.shared.applying.store(true, Ordering::Release);
        }
        for _ in 0..MAX_COMMANDS_PER_BLOCK {
            // Never pop a command unless its garbage (if any) can be returned without dropping it
            // here. A transport command returns nothing, so one at the head still applies: a
            // full return queue never holds up a Stop. The order of the queue is kept.
            if self.garbage.free_slots() == 0
                && !matches!(self.commands.peek(), Some(Command::Transport(_)))
            {
                break;
            }
            let Some(command) = self.commands.pop() else {
                break;
            };
            self.apply(command);
        }
    }

    /// `true` when a Play now would not start on missing audio: every streamed clip under
    /// the playhead has its first block (offline renders wait for their sources themselves).
    fn play_sources_ready(&mut self) -> bool {
        if self.config.mode != ProcessMode::Realtime {
            return true;
        }
        let Some(start) = self.transport.play_start(&self.tempo) else {
            return true;
        };
        self.session
            .sources_ready(start, self.first_frames as usize)
    }

    /// Starts the transport for a Play that has been waiting for its sources, once they are
    /// loaded or [`PLAY_SOURCE_WAIT_SECONDS`] have passed.
    fn continue_play_wait(&mut self, frames: u32) {
        let Some(waited) = self.play_wait else {
            return;
        };
        let waited = waited.saturating_add(frames);
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a quarter of a second of frames"
        )]
        let limit = (self.config.sample_rate * PLAY_SOURCE_WAIT_SECONDS) as u32;
        let ready = self.play_sources_ready();
        if !ready && waited < limit {
            self.play_wait = Some(waited);
            return;
        }
        self.play_wait = None;
        self.transport.apply(TransportCommand::Play, &self.tempo);
        self.shared.play_waits.fetch_add(1, Ordering::Relaxed);
        if !ready {
            self.shared
                .play_wait_timeouts
                .fetch_add(1, Ordering::Relaxed);
        }
        self.shared
            .play_wait_frames
            .store(u64::from(waited), Ordering::Relaxed);
    }

    /// Applies a transport command. A Play (or a toggle into play) of a live engine whose
    /// streamed clips under the playhead are not loaded yet is held back: the transport stays
    /// stopped, which keeps the clips loading, and [`continue_play_wait`](Self::continue_play_wait)
    /// starts it. A Stop, a Pause or a second toggle while it waits cancels the start.
    fn apply_transport(&mut self, command: TransportCommand) {
        let starts = matches!(
            command,
            TransportCommand::Play | TransportCommand::TogglePlay
        ) && self.transport.play_state() == PlayState::Stopped;
        if starts {
            if self.play_wait.is_some() {
                if command == TransportCommand::TogglePlay {
                    self.play_wait = None;
                }
                return;
            }
            // Pattern mode plays no arrangement clip: nothing to wait for.
            if !self.transport.pattern_mode() && !self.play_sources_ready() {
                self.play_wait = Some(0);
                return;
            }
            self.shared.play_wait_frames.store(0, Ordering::Relaxed);
        } else if matches!(command, TransportCommand::Stop | TransportCommand::Pause) {
            self.play_wait = None;
            // A Stop while stopped is the panic gesture: notes held by a lost note-off no
            // longer keep the graph awake.
            if command == TransportCommand::Stop
                && self.transport.state().play_state == PlayState::Stopped
            {
                self.idle.held = 0;
            }
        }
        self.transport.apply(command, &self.tempo);
    }

    /// Length in beats of the pattern Pattern mode plays: the active pattern of the session's
    /// set, or the 16 steps of an empty pattern without one. Real-time safe.
    fn active_pattern_beats(&self) -> f64 {
        self.session
            .patterns()
            .and_then(|set| set.pattern(usize::from(self.active_pattern)))
            .map_or(DEFAULT_PATTERN_BEATS, |pattern| pattern.pattern_beats())
    }

    fn apply(&mut self, command: Command) {
        // Whatever the control side sends wakes the session graph for this block.
        self.idle.poked = true;
        match command {
            Command::Transport(t) => self.apply_transport(t),
            Command::SetTempoMap(map) => {
                if (map.sample_rate() - self.config.sample_rate).abs() > 1e-6 {
                    self.give_back(Garbage::Rejected(Command::SetTempoMap(map)));
                    return;
                }
                self.transport.rebase(&self.tempo, &map);
                let old = core::mem::replace(&mut self.tempo, map);
                self.give_back(Garbage::TempoMap(old));
            }
            Command::SetSession(mut plan) => {
                if !plan.is_compatible(&self.config) {
                    self.give_back(Garbage::Rejected(Command::SetSession(plan)));
                    return;
                }
                if *plan.tempo != *self.tempo {
                    match plan.tempo_follow() {
                        TempoFollow::Beats => self.transport.rebase(&self.tempo, &plan.tempo),
                        TempoFollow::Time => {
                            self.transport.rebase_keeping_time(&self.tempo, &plan.tempo);
                        }
                    }
                }
                core::mem::swap(&mut self.tempo, &mut plan.tempo);
                plan.adopt(&mut self.session);
                core::mem::swap(&mut self.session, &mut plan);
                self.session_loaded = true;
                self.give_back(Garbage::Session(plan));
            }
            Command::SetTrack { track, change } => {
                if matches!(change, TrackChange::AllNotesOff) {
                    self.idle.held = 0;
                }
                self.session.apply_change(track, change);
            }
            Command::SetParameterBase {
                track,
                slot,
                parameter,
                value,
            } => {
                self.session
                    .set_parameter_base(track, slot, parameter, value);
            }
            Command::SetMasterGain(gain) => {
                if gain.is_finite() {
                    self.master_gain = gain.max(0.0);
                }
            }
            Command::SetMasterMute(mute) => self.master_mute = mute,
            Command::PatternLaneNote {
                pattern,
                lane,
                body,
            } => {
                let _ = self.session.pattern_lane_note(pattern, lane, body);
            }
            Command::SetMasterPan(pan) => {
                self.master_pan = if pan.is_nan() {
                    0.0
                } else {
                    pan.clamp(-1.0, 1.0)
                };
            }
            Command::SetScrubbing(scrubbing) => self.session.set_scrubbing(scrubbing),
            Command::SetPlayMode(mode) => {
                self.session.set_play_mode(mode);
                self.transport
                    .set_pattern_mode(mode == crate::transport::PlayMode::Pattern);
            }
            Command::SetActivePattern(pattern) => {
                if usize::from(pattern) < PATTERN_COUNT {
                    self.active_pattern = pattern;
                }
            }
            Command::SetPatternLoop(range) => self.pattern_loop = range,
            Command::LocatePattern(beats) => {
                if beats.is_finite() {
                    self.pattern_cursor = self.tempo.beats_to_samples(beats.max(0.0));
                }
            }
            Command::SetProjectActive(active) => {
                if active && !self.project_active {
                    // Back on: the first block fades in from the silence.
                    self.recovery_fade = true;
                }
                self.project_active = active;
            }
            Command::SetMetronome { enabled, gain } => {
                self.metronome_enabled = enabled;
                if gain.is_finite() {
                    self.metronome_gain = gain.max(0.0);
                }
            }
            Command::SetMetronomeAccent(accent_bars) => self.metronome_accent_bars = accent_bars,
            Command::SetRecorder(recorder) => {
                if let Some(old) = core::mem::replace(&mut self.recorder, recorder) {
                    self.give_back(Garbage::Recorder(old));
                }
            }
            Command::SetOutputHistory(ring) => {
                if let Some(old) = core::mem::replace(&mut self.output_history, ring) {
                    self.give_back(Garbage::RetroAudio(old));
                }
            }
            Command::SetRetroAudio(ring) => {
                if let Some(old) = core::mem::replace(&mut self.retro_audio, ring) {
                    self.give_back(Garbage::RetroAudio(old));
                }
            }
            Command::SetVoiceInput(ring) => {
                if let Some(old) = core::mem::replace(&mut self.voice_input, ring) {
                    self.give_back(Garbage::RetroAudio(old));
                }
            }
            Command::AttachCapture(session) => {
                if let Err(session) = self.capture.attach(session) {
                    self.give_back(Garbage::Rejected(Command::AttachCapture(session)));
                }
            }
            Command::DetachCapture => {
                if let Some(session) = self.capture.detach() {
                    self.give_back(Garbage::Capture(session));
                }
            }
            Command::SetTranslationCheck(monitor) => {
                if let Some(old) = self.translation_check.replace(monitor) {
                    self.give_back(Garbage::TranslationCheck(old));
                }
            }
            Command::SetReference(voice) => {
                // An offline engine (export, bounce, freeze, clip preview) never plays a
                // reference: it goes straight back.
                let back = if self.config.mode == ProcessMode::Realtime {
                    self.reference.replace(&self.shared.reference, voice)
                } else {
                    voice
                };
                if let Some(old) = back {
                    self.give_back(Garbage::Reference(old));
                }
            }
            Command::SetSyncClock(clock) => {
                if let Some(old) = core::mem::replace(&mut self.sync_clock, clock) {
                    self.give_back(Garbage::SyncClock(old));
                }
            }
            Command::SetInputMixer(mut mixer) => {
                // The Monitor switches are session state: a rebuilt mixer keeps them.
                if let (Some(new), Some(old)) = (mixer.as_deref_mut(), self.input_mixer.as_deref())
                {
                    new.adopt_monitors(old);
                }
                if let Some(old) = core::mem::replace(&mut self.input_mixer, mixer) {
                    self.give_back(Garbage::InputMixer(old));
                }
            }
            Command::SetCueMix { mix, change } => {
                self.session.set_cue_mix(usize::from(mix), change);
            }
            Command::SetPatternSet(set) => {
                if let Some(old) = self.session.set_patterns(set) {
                    self.give_back(Garbage::PatternSet(old));
                }
            }
            Command::SetStage(mut stage) => {
                // What the old player plays goes on in the new one.
                if let Some(old) = self.stage.as_deref() {
                    stage.adopt(old);
                }
                if let Some(old) = self.stage.replace(stage) {
                    self.give_back(Garbage::Stage(old));
                }
            }
            Command::Stage(request) => {
                if let Some(stage) = self.stage.as_deref_mut() {
                    stage.request(request);
                }
            }
            Command::LooperArm { looper, rt } => {
                if let Some(old) = self.loopers.arm(usize::from(looper), rt) {
                    self.give_back(Garbage::Looper(old));
                }
            }
            Command::LooperLayer {
                looper,
                generation,
                layer,
            } => {
                if let Some(layer) = self.loopers.spare(usize::from(looper), generation, layer) {
                    self.give_back(Garbage::LoopLayer {
                        looper,
                        finished: false,
                        layer,
                    });
                }
            }
            Command::Looper {
                looper,
                generation,
                request,
            } => {
                if let Some(old) = self
                    .loopers
                    .request(usize::from(looper), generation, request)
                {
                    self.give_back(Garbage::Looper(old));
                }
            }
            Command::SetInputStrip { strip, change } => {
                if let Some(mixer) = self.input_mixer.as_deref_mut() {
                    mixer.apply(strip, change);
                }
            }
            Command::StartAudition(mut voice) => {
                self.shared
                    .audition_generation
                    .store(voice.generation(), Ordering::Relaxed);
                // A swapped buffer picks up the playhead of the voice it replaces.
                if voice.follows_previous()
                    && let Some(old) = self.audition.as_deref()
                {
                    voice.continue_from(old);
                }
                // The sounding voice fades out next to the new one. A voice that was still
                // fading from an earlier replacement is cut: one object back per command.
                let replaced = self.audition.replace(voice).map(|mut old| {
                    old.release();
                    old
                });
                if let Some(cut) = core::mem::replace(&mut self.audition_outgoing, replaced) {
                    self.give_back(Garbage::Audition(cut));
                }
            }
            Command::StopAudition => {
                if let Some(voice) = self.audition.as_mut() {
                    voice.release();
                }
            }
            Command::StopAuditionOf(generation) => {
                if let Some(voice) = self.audition.as_mut()
                    && voice.generation() == generation
                {
                    voice.release();
                }
            }
            Command::ShapeAudition {
                generation,
                shaping,
            } => {
                if let Some(voice) = self.audition.as_mut()
                    && voice.generation() == generation
                {
                    voice.reshape(&shaping);
                }
            }
            Command::StartLoopback(mut probe) => {
                let refusal = if self.loopback.is_some() {
                    Some(LoopbackError::AlreadyRunning)
                } else if self.transport.play_state() != PlayState::Stopped {
                    Some(LoopbackError::TransportRunning)
                } else if self.block_recorded {
                    Some(LoopbackError::Recording)
                } else {
                    None
                };
                match refusal {
                    Some(reason) => {
                        probe.end(reason);
                        self.give_back(Garbage::Loopback(probe));
                    }
                    None => self.loopback = Some(probe),
                }
            }
            Command::StopLoopback => {
                if let Some(probe) = self.loopback.as_deref_mut() {
                    probe.end(LoopbackError::Cancelled);
                }
            }
            Command::SetMacro { source_id, value } => self.session.set_macro(source_id, value),
            Command::PublishModulation { key, value } => {
                self.session.publish_modulation(key, value);
            }
        }
    }

    /// The loopback measure's part of a block ([`crate::loopback`]), after everything else:
    /// the normal output fades out while a measure runs and back in after it (a ramp of
    /// [`MUTE_RAMP_SECONDS`](crate::loopback::MUTE_RAMP_SECONDS), no step), the probe adds
    /// its clicks and records the first input. Transport or recording end the measure. A
    /// finished probe leaves through the return queue; while the queue is full it waits, and
    /// the output already fades back in. Real-time safe.
    fn loopback_stage(
        &mut self,
        input: &AudioView<'_>,
        output: &mut AudioViewMut<'_>,
        frames: usize,
        recording: bool,
    ) {
        if self.loopback.is_none() && self.loopback_gain >= 1.0 {
            return;
        }
        let playing = self.transport.play_state() != PlayState::Stopped;
        if let Some(probe) = self.loopback.as_deref_mut() {
            if recording {
                probe.end(LoopbackError::Recording);
            } else if playing {
                probe.end(LoopbackError::TransportRunning);
            }
        }
        // A finished probe no longer holds the output down, even while it waits for room in
        // the return queue.
        let measuring = self.loopback.as_ref().is_some_and(|p| !p.is_done());
        let target = if measuring { 0.0 } else { 1.0 };
        #[allow(clippy::cast_possible_truncation, reason = "a gain step")]
        let step =
            (1.0 / (crate::loopback::MUTE_RAMP_SECONDS * self.config.sample_rate).max(1.0)) as f32;
        let start = self.loopback_gain;
        let next = |gain: f32| {
            if target > gain {
                (gain + step).min(target)
            } else {
                (gain - step).max(target)
            }
        };
        let frames = frames.min(output.frames());
        let mut main = output.slice_mut(0..frames);
        for samples in main.channels_mut() {
            let mut gain = start;
            for s in samples.iter_mut() {
                gain = next(gain);
                *s *= gain;
            }
        }
        #[allow(clippy::cast_precision_loss, reason = "a block of frames")]
        let moved = step * frames as f32;
        self.loopback_gain = if target > start {
            (start + moved).min(target)
        } else {
            (start - moved).max(target)
        };
        if let Some(probe) = self.loopback.as_deref_mut() {
            probe.process(input, &mut main, frames);
        }
        if self.loopback.as_ref().is_some_and(|p| p.is_done())
            && self.garbage.free_slots() > 1
            && let Some(probe) = self.loopback.take()
        {
            self.give_back(Garbage::Loopback(probe));
        }
    }

    fn give_back(&mut self, garbage: Garbage) {
        // `drain_commands` guarantees a free slot before popping the command that produced this.
        let pushed = self.garbage.push(garbage);
        debug_assert!(pushed.is_ok(), "garbage queue overflow");
        if let Err(item) = pushed {
            // Unreachable by construction; leak rather than free on the audio thread.
            core::mem::forget(item);
        }
    }

    /// A block of a project that is off: the session is not processed, nothing is monitored or
    /// recorded and live MIDI is dropped (a note played meanwhile does not sound when the
    /// project comes back), except what ends a sound: a note held when the project went off
    /// and let go meanwhile ends when it comes back, instead of hanging. The output fades from
    /// its last sample to silence, then stays silent. Real-time safe.
    fn power_off(&mut self, mut output: AudioViewMut<'_>, time: &StreamTime) {
        self.live_delayed.keep_releases();
        while let Some(item) = self.live_midi.pop() {
            let kept = match item {
                LiveItem::Now { epoch, .. }
                | LiveItem::Later { epoch, .. }
                | LiveItem::Lane { epoch, .. }
                | LiveItem::LaneRelease { epoch, .. }
                    if epoch != 0 && epoch != self.live_epoch =>
                {
                    true
                }
                LiveItem::Now { event, .. } | LiveItem::Later { event, .. } => {
                    self.live_delayed.hold_release(event)
                }
                LiveItem::Lane { note, .. } => match note.body {
                    EventBody::NoteOff { channel, key, .. } => {
                        self.lane_releases
                            .schedule_off((note.pattern, note.lane, channel, key))
                    }
                    _ => true,
                },
                LiveItem::LaneRelease { key, .. } => self.lane_releases.schedule_off(key),
                LiveItem::Cancel { .. } => true,
            };
            if !kept {
                self.shared
                    .dropped_live_midi
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        self.live_last_ns = time.host_time_ns;
        let frames = output.frames();
        #[allow(clippy::cast_precision_loss, reason = "block lengths are small")]
        let step = 1.0 / frames.max(1) as f32;
        for (ch, samples) in output.channels_mut().enumerate() {
            let start = self.last_output.get(ch).copied().unwrap_or(0.0);
            for (i, s) in samples.iter_mut().enumerate() {
                #[allow(clippy::cast_precision_loss, reason = "block lengths are small")]
                let position = (i + 1) as f32 * step;
                *s = start * (1.0 - position).max(0.0);
            }
        }
        self.last_output = [0.0; GUARD_CHANNELS];
    }

    /// Takes the live MIDI events that arrived since the last block, places each at its frame
    /// of this block and hands it to the recorder. Real-time safe.
    fn collect_live_midi(&mut self, frames: u32, time: &StreamTime) {
        self.live_block.clear();
        self.live_lanes.clear();
        let window_start = self.live_last_ns;
        let sample_rate = self.config.sample_rate;
        // An event of the previous period keeps its place in that period, one block later.
        let stamped_ns = |host_time_ns: u64| {
            if host_time_ns == 0 || window_start == 0 || frames == 0 {
                0
            } else {
                let seconds = host_time_ns.saturating_sub(window_start) as f64 * 1e-9;
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "a non-negative frame count, limited to the block below"
                )]
                let frame = (seconds * sample_rate) as u64;
                u32::try_from(frame).unwrap_or(u32::MAX).min(frames - 1)
            }
        };
        let stamped = |event: &LiveMidiEvent| stamped_ns(event.host_time_ns);
        // A checked event of another project is dropped, not counted as lost.
        let current = self.live_epoch;
        let stale = |epoch: u64| epoch != 0 && epoch != current;
        let Self {
            live_midi,
            live_block,
            live_lanes,
            live_delayed,
            lane_releases,
            recorder,
            shared,
            ..
        } = self;
        let ms_frames = |ms: u32| {
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "a short delay in frames"
            )]
            let frames = (f64::from(ms) * 1e-3 * sample_rate) as u64;
            frames
        };
        // Places one event at `frame` of this block and hands it to the recorder; `false` when
        // the block holds all it can.
        fn place(
            live_block: &mut Vec<(u32, TrackId, EventBody)>,
            recorder: &mut Option<Box<RecorderRt>>,
            start: u64,
            frame: u32,
            event: &LiveMidiEvent,
        ) -> bool {
            if live_block.len() >= live_block.capacity() {
                return false;
            }
            if let Some(recorder) = recorder.as_mut()
                && event.port != AUDITION_PORT
            {
                let position = start.saturating_add(u64::from(frame));
                let _ = recorder.push_midi(position, event.port, event.track, event.body);
            }
            live_block.push((frame, event.track, event.body));
            true
        }
        let start = time.sample_position;
        // What was let go while the project was off, before anything played since.
        live_delayed.release_off(|frame, event| place(live_block, recorder, start, frame, event));
        lane_releases.release_off(|frame, key| {
            if live_lanes.len() >= live_lanes.capacity() {
                return false;
            }
            live_lanes.push((frame, key.0, key.1, lane_note_off(key)));
            true
        });
        while live_block.len() < live_block.capacity() {
            let Some(item) = live_midi.pop() else {
                break;
            };
            match item {
                LiveItem::Now { epoch, .. }
                | LiveItem::Later { epoch, .. }
                | LiveItem::Lane { epoch, .. }
                | LiveItem::LaneRelease { epoch, .. }
                    if stale(epoch) => {}
                LiveItem::LaneRelease { key, delay_ms, .. } => {
                    if !lane_releases.schedule(key, ms_frames(delay_ms)) {
                        // No room to wait: end it now rather than never.
                        if live_lanes.len() < live_lanes.capacity() {
                            live_lanes.push((0, key.0, key.1, lane_note_off(key)));
                        } else {
                            shared.dropped_live_midi.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                LiveItem::Lane { note, .. } => {
                    let note_event = matches!(
                        note.body,
                        EventBody::NoteOn { .. } | EventBody::NoteOff { .. }
                    );
                    if !note_event {
                        // Only notes play on a lane.
                    } else if live_lanes.len() < live_lanes.capacity() {
                        live_lanes.push((
                            stamped_ns(note.host_time_ns),
                            note.pattern,
                            note.lane,
                            note.body,
                        ));
                    } else {
                        shared.dropped_live_midi.fetch_add(1, Ordering::Relaxed);
                    }
                }
                LiveItem::Now { event, .. } => {
                    place(live_block, recorder, start, stamped(&event), &event);
                }
                LiveItem::Later {
                    event,
                    delay_frames,
                    tag,
                    ..
                } => {
                    let due = u64::from(stamped(&event)) + u64::from(delay_frames);
                    if !live_delayed.hold(event, due, tag) {
                        // Early rather than never for a note-off.
                        let played = matches!(event.body, EventBody::NoteOff { .. })
                            && place(live_block, recorder, start, stamped(&event), &event);
                        if !played {
                            shared.dropped_live_midi.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                LiveItem::Cancel { track, tag } => live_delayed.cancel(track, tag),
            }
        }
        live_delayed.release(frames, |frame, event| {
            place(live_block, recorder, start, frame, event)
        });
        lane_releases.release(frames, |frame, key| {
            if live_lanes.len() >= live_lanes.capacity() {
                return false;
            }
            live_lanes.push((frame, key.0, key.1, lane_note_off(key)));
            true
        });
        // Frame order (a timed release may fall before a stamped note queued earlier): a
        // stable insertion sort, in place, on a list of at most a few hundred notes.
        for i in 1..live_lanes.len() {
            let mut j = i;
            while j > 0 && live_lanes[j - 1].0 > live_lanes[j].0 {
                live_lanes.swap(j - 1, j);
                j -= 1;
            }
        }
        self.live_last_ns = time.host_time_ns;
    }

    /// Renders at most `max_block_frames` frames starting at frame `base` of the device block.
    /// Returns (recording happened, master peak).
    fn render_chunk(
        &mut self,
        base: u32,
        frames: u32,
        input: AudioView<'_>,
        mut output: AudioViewMut<'_>,
    ) -> (bool, [f32; 2]) {
        let plan = self.transport.plan_block(frames, &self.tempo);
        if plan.flags.stopped {
            // Legacy: Stop puts the pattern cursor back at the pattern start.
            self.pattern_cursor = 0;
        }
        let device_input = !input.is_empty();
        let pattern_mode = self.transport.pattern_mode();
        let pattern_beats = self.active_pattern_beats();
        self.master.set_frames(frames as usize);
        self.master.clear();
        let mut recording = false;
        let sample_rate = self.config.sample_rate;
        // The input mixer shapes the device input before the recorder and the monitoring
        // tracks see it.
        if let Some(mixer) = self.input_mixer.as_deref_mut()
            && !input.is_empty()
        {
            mixer.process(&input);
        }
        let (monitor_in, record_in) = match self.input_mixer.as_deref() {
            Some(mixer) if !input.is_empty() => (mixer.monitor(), mixer.record()),
            _ => (input, input),
        };
        if let Some(recorder) = self.recorder.as_mut() {
            let late = match self.input_mixer.as_deref() {
                Some(mixer) if !input.is_empty() => mixer.record_latency(),
                _ => 0,
            };
            recorder.set_insert_latency(late);
        }
        let monitoring = self.config.mode == ProcessMode::Realtime && !monitor_in.is_empty();
        // Idle gating: anything that may make sound wakes the graph on this block.
        // A command or a wake request only nudges: it runs the graph for a short hold, so a
        // control side that sends now and then never keeps a stopped project awake (legacy
        // runs no graph while stopped unless something sounds).
        let mut sources = 0;
        for (on, bit) in [
            (core::mem::take(&mut self.idle.poked), wake_source::COMMAND),
            (
                self.shared.wake.swap(false, Ordering::Relaxed),
                wake_source::WAKE_REQUEST,
            ),
            (self.session.editor_woken(), wake_source::EDITOR),
            (self.session.host_edit_woken(), wake_source::HOST_EDIT),
            (
                plan.segments()
                    .iter()
                    .any(|s| !matches!(s.kind, SegmentKind::Stopped)),
                wake_source::ROLLING,
            ),
            (!self.live_block.is_empty(), wake_source::LIVE_MIDI),
            (!self.live_lanes.is_empty(), wake_source::LIVE_LANES),
            (self.idle.held > 0, wake_source::HELD_NOTES),
            (
                self.audition.is_some() || self.audition_outgoing.is_some(),
                wake_source::AUDITION,
            ),
            (self.loopback.is_some(), wake_source::LOOPBACK),
            (self.loopers.busy(), wake_source::LOOPERS),
            (
                self.recorder.as_ref().is_some_and(|r| r.is_capturing()),
                wake_source::RECORDING,
            ),
            (
                device_input && self.session.monitors_input(),
                wake_source::MONITORING,
            ),
        ] {
            if on {
                sources |= bit;
            }
        }
        self.idle.sources |= sources;
        if self.config.mode != ProcessMode::Realtime
            || sources
                & !(wake_source::COMMAND | wake_source::WAKE_REQUEST | wake_source::HOST_EDIT)
                != 0
        {
            self.idle.wake();
        } else if sources != 0 {
            self.idle.nudge(
                nudge_frames(self.config.sample_rate),
                idle_frames(self.config.sample_rate),
            );
        }
        self.session.begin_cues(frames as usize);
        if let Some(loudness) = self.loudness.as_deref_mut() {
            loudness.begin();
        }
        // While modulation runs, rolling segments are cut on the timeline grid: the sources
        // are evaluated once per grid cell, at the same timeline samples whatever the device
        // block.
        let grid = self.session.segment_grid();
        for piece in plan.segments().iter().flat_map(|s| s.on_grid(grid)) {
            let segment = &piece;
            recording |= segment.recording;
            self.block_rolled |= segment.is_rolling();
            self.block_counting |= matches!(segment.kind, SegmentKind::CountIn { .. });
            if segment.is_rolling() && self.block_roll_origin.is_none() {
                self.block_roll_origin =
                    Some(segment.start - i64::from(base) - i64::from(segment.offset));
            }
            // Every segment, stopped and count-in included: the recorder's clock is their sum.
            if let Some(recorder) = self.recorder.as_mut() {
                recorder.capture(segment, &record_in);
            }
            let start = segment.offset as usize;
            let end = start + segment.frames as usize;
            if end > self.master.frames() || start >= end {
                continue;
            }
            // Pattern mode: the pattern plays from its cursor, and plug-ins are told that
            // position (legacy: the host position they read is the pattern cursor).
            let pattern_at = self.pattern_cursor;
            let pattern_rolls = pattern_mode && segment.is_rolling();
            self.session.set_pattern_position(PatternPosition {
                pattern: self.active_pattern,
                cursor: pattern_at,
                loop_range: self.pattern_loop,
            });
            let told = if pattern_rolls {
                Segment {
                    start: pattern_at,
                    ..*segment
                }
            } else {
                *segment
            };
            let mut info = self.transport.info(&told, &self.tempo);
            info.host_time_ns = self.block_host_ns;
            info.deadline_ns = self.block_deadline_ns;
            info.continuous_frames =
                self.continuous_frames + u64::from(base) + u64::from(segment.offset);
            // Live MIDI of this segment, at segment frames.
            if self.live_in_plan {
                self.session.clear_live_midi();
                self.live_in_plan = false;
            }
            let from = base.saturating_add(segment.offset);
            let to = from.saturating_add(segment.frames);
            for &(frame, track, body) in &self.live_block {
                if frame >= from && frame < to {
                    self.live_in_plan |= self
                        .session
                        .push_live_midi(track, Event::new(frame - from, body));
                }
            }
            for &(frame, pattern, lane, body) in &self.live_lanes {
                if frame >= from && frame < to {
                    let _ = self
                        .session
                        .pattern_lane_note_at(pattern, lane, body, frame - from);
                }
            }
            if monitoring {
                self.session
                    .set_monitor_input(&monitor_in, start, segment.frames as usize);
            }
            // The Clip Stage plays into its tracks, in front of their inserts.
            if let Some(stage) = self.stage.as_deref_mut() {
                let beat = self.tempo.samples_to_beats(segment.start);
                let step = self.tempo.bpm_at_sample(segment.start) / 60.0 / sample_rate;
                let mut sink = StageSink {
                    plan: &mut self.session,
                    live: &mut self.live_in_plan,
                    fed: &mut self.idle.fed,
                };
                stage.process(
                    beat,
                    step,
                    segment.frames as usize,
                    segment.is_rolling(),
                    &mut sink,
                );
            }
            // The live loopers record the segment and play into their tracks, like the stage.
            if self.loopers.busy() {
                let bpm = self.tempo.bpm_at_sample(segment.start);
                let block = LoopBlock {
                    beat: self.tempo.samples_to_beats(segment.start),
                    step: bpm / 60.0 / sample_rate,
                    bpm,
                    frames: segment.frames as usize,
                    rolling: segment.is_rolling(),
                    input: if record_in.frames() < end {
                        AudioView::empty()
                    } else {
                        record_in.slice(start..end)
                    },
                    live: &self.live_block,
                    live_from: from,
                };
                let mut sink = StageSink {
                    plan: &mut self.session,
                    live: &mut self.live_in_plan,
                    fed: &mut self.idle.fed,
                };
                self.loopers.process(&block, &mut sink);
            }
            let mut out = self.master.view_mut();
            let mut out = out.slice_mut(start..end);
            // The Clip Stage or a looper handed the tracks something: awake from here on.
            if self.live_in_plan || core::mem::take(&mut self.idle.fed) {
                self.idle.wake();
                self.idle.sources |= wake_source::FED;
            }
            if !self.idle.asleep {
                self.session.process_segment(segment, &info, &mut out);
            }
            // Master loudness: the song programme of rolling segments with the master gain,
            // before the click joins it (legacy: the analyser hears graph and patterns only).
            if segment.is_rolling()
                && let Some(loudness) = self.loudness.as_deref_mut()
            {
                loudness.measure(out.channel(0), out.channel(1), self.master_gain);
            }
            let lost = self.session.take_live_overflow();
            if lost > 0 {
                self.shared
                    .dropped_live_midi
                    .fetch_add(lost, Ordering::Relaxed);
            }
            // A resting graph rendered no sends: the cue mixes stay silent rather than adding
            // the sends of the last block it ran.
            if !self.idle.asleep {
                self.session.collect_cues(start);
            }
            match segment.kind {
                SegmentKind::Rolling if self.metronome_enabled => {
                    // The session's audio leaves the graph `latency_frames` late (plug-in delay
                    // compensation); the click is shifted to stay on it.
                    let latency = i64::from(self.session.latency_frames());
                    let gain = self.metronome_gain;
                    let accent = self.metronome_accent_bars;
                    if pattern_mode {
                        // Pattern mode clicks on the pattern cursor, piece by piece across
                        // its wraps.
                        let tempo = &*self.tempo;
                        LoopSamples::resolve(tempo, pattern_beats, self.pattern_loop).split(
                            pattern_at,
                            i64::from(segment.frames),
                            |t0, t1, offset, _| {
                                let from = usize::try_from(offset).unwrap_or(0);
                                let to = usize::try_from(offset + t1 - t0).unwrap_or(from);
                                metronome::render_with_accents(
                                    tempo,
                                    t0 - latency,
                                    &mut out.slice_mut(from..to),
                                    gain,
                                    accent,
                                );
                            },
                        );
                    } else {
                        metronome::render_with_accents(
                            &self.tempo,
                            segment.start - latency,
                            &mut out,
                            gain,
                            accent,
                        );
                    }
                }
                SegmentKind::CountIn {
                    elapsed,
                    total,
                    samples_per_beat,
                } => {
                    let signature = self
                        .tempo
                        .time_signature_at_beats(self.tempo.samples_to_beats(segment.start));
                    CountIn::with_grid(sample_rate, samples_per_beat, total, signature)
                        .with_bar_accents(self.metronome_accent_bars)
                        .render(elapsed, &mut out, self.metronome_gain);
                }
                SegmentKind::Rolling | SegmentKind::Stopped => {}
            }
            if pattern_rolls {
                self.pattern_cursor = advance_pattern_cursor(
                    &self.tempo,
                    pattern_beats,
                    self.pattern_loop,
                    pattern_at,
                    i64::from(segment.frames),
                );
            }
        }

        let gain = self.master_gain;
        let mut master = self.master.view_mut();
        // Previews join the master in front of its gain and its meters (1.x: the master fader
        // scales a preview and the master meters show it), behind the programme loudness, which
        // stays song-only.
        {
            let mut channels = master.channels_mut();
            if let (Some(left), Some(right)) = (channels.next(), channels.next()) {
                for voice in [&mut self.audition, &mut self.audition_outgoing]
                    .into_iter()
                    .flatten()
                {
                    voice.render_add(left, right);
                }
            }
        }
        if (gain - 1.0).abs() > f32::EPSILON {
            master.scale(gain);
        }
        // Mute and balance behind the gain (legacy master node: mute after its inserts, pan
        // with its fader, both before its meter).
        self.master_shape.apply(
            &mut master,
            if self.master_mute { 0.0 } else { 1.0 },
            self.master_pan,
        );
        // The song loop bridge, behind the master gain: a wrap starts from the last frame
        // before it. Whatever else breaks the timeline (stop, start, locate) starts afresh.
        let ramp = loop_bridge::ramp_frames(sample_rate);
        for segment in plan.segments() {
            let start = segment.offset as usize;
            let end = start + segment.frames as usize;
            if end > master.frames() || start >= end {
                continue;
            }
            if !segment.is_rolling() || (segment.discontinuity && !segment.looped) {
                self.loop_bridge.reset();
            }
            let (left, right) = master.channel_pair_mut(0, 1);
            self.loop_bridge.process(
                &mut left[start..end],
                &mut right[start..end],
                segment.looped,
                ramp,
            );
        }
        if let Some(loudness) = self.loudness.as_deref_mut() {
            loudness.publish();
        }
        let mut peak = [0.0f32; 2];
        for (ch, p) in peak.iter_mut().enumerate() {
            *p = master
                .channel(ch)
                .iter()
                .fold(0.0f32, |acc, s| acc.max(s.abs()));
        }
        // The reference A/B: behind every measurement of the mix, in front of the
        // monitor routes only. A cue mix on Phones is not replaced (its feed is separate).
        if self.reference.active() {
            for segment in plan.segments() {
                let start = segment.offset as usize;
                let end = start + segment.frames as usize;
                if end > master.frames() || start >= end {
                    continue;
                }
                let (left, right) = master.channel_pair_mut(0, 1);
                self.reference.segment(
                    &self.shared.reference,
                    &mut left[start..end],
                    &mut right[start..end],
                    start,
                    segment.start,
                    segment.is_rolling(),
                );
            }
            self.reference.finish(&self.shared.reference);
        }
        // Main and Phones: the master on their device output pairs, silence elsewhere. Phones
        // plays the finished block of its cue mix instead when one is selected.
        let feed = self
            .shared
            .control_room
            .phones_cue()
            .and_then(|mix| self.session.cue_feed(mix));
        self.control_room.route_with(
            &self.shared.control_room,
            &master.as_view(),
            feed.as_ref(),
            &mut output,
        );
        // The cue mixes join their hardware outputs behind the master.
        self.session.write_cues(&mut output);
        (recording, peak)
    }

    fn publish(
        &mut self,
        frames: u32,
        time: StreamTime,
        recording: bool,
        peak: [f32; 2],
        load: f32,
    ) {
        let state = self.transport.state();
        let shared = &self.shared;
        shared
            .session_generation
            .store(self.session.generation(), Ordering::Release);
        shared
            .session_loaded
            .store(self.session_loaded, Ordering::Release);
        shared.playhead.store(state.position, Ordering::Relaxed);
        shared
            .pattern_playhead
            .store(self.pattern_cursor, Ordering::Relaxed);
        shared
            .play_state
            .store(play_state_code(state.play_state), Ordering::Relaxed);
        shared.master_peak[0].store(peak[0], Ordering::Relaxed);
        shared.master_peak[1].store(peak[1], Ordering::Relaxed);
        shared.load.store(load, Ordering::Relaxed);
        shared.xruns.store(self.xruns, Ordering::Relaxed);
        shared.overruns.store(self.overruns, Ordering::Relaxed);
        if let Some(counters) = self.session.exec_counters() {
            shared
                .graph_nodes_processed
                .store(counters.processed, Ordering::Relaxed);
            shared
                .graph_helper_joins
                .store(counters.helper_joins, Ordering::Relaxed);
        }
        #[allow(
            clippy::cast_possible_truncation,
            reason = "at most hyperion_rt::pool::MAX_WORKERS"
        )]
        shared
            .graph_workers
            .store(self.session.worker_count() as u32, Ordering::Relaxed);
        shared.audition_active.store(
            self.audition.as_ref().is_some_and(|v| !v.is_finished()),
            Ordering::Relaxed,
        );
        if let Some(voice) = self.audition.as_ref() {
            shared
                .audition_position
                .store(voice.position_seconds().to_bits(), Ordering::Relaxed);
        }

        let playhead_beats = self.tempo.samples_to_beats(state.position);
        // In pattern mode the tempo is read where the pattern plays (its cursor runs on the
        // map from beat 0), as 1.x reads it at the pattern playhead; the held song playhead says
        // nothing about what is heard.
        let tempo_beats = if self.transport.pattern_mode() {
            self.tempo.samples_to_beats(self.pattern_cursor)
        } else {
            playhead_beats
        };
        let bpm = self.tempo.bpm_at_beats(tempo_beats);
        let mut flags = 0;
        if state.play_state == PlayState::Playing {
            flags |= RETRO_PLAYING;
        }
        if recording {
            flags |= RETRO_RECORDING;
        }
        if self.transport.loop_range(&self.tempo).is_some() {
            flags |= RETRO_LOOPING;
        }
        shared.retro_beat.store(playhead_beats, Ordering::Relaxed);
        #[allow(clippy::cast_possible_truncation, reason = "a tempo in bpm")]
        shared.retro_bpm.store(bpm as f32, Ordering::Relaxed);
        shared.retro_flags.store(flags, Ordering::Relaxed);
        shared
            .retro_host_ns
            .store(time.host_time_ns, Ordering::Relaxed);
        let frame = Telemetry {
            block_index: self.block_index,
            device_position: time.sample_position,
            host_time_ns: time.host_time_ns,
            frames,
            play_state: state.play_state,
            play_pending: self.play_wait.is_some(),
            playhead: state.position,
            playhead_beats,
            pattern_playhead: self.pattern_cursor,
            pattern_playhead_beats: self.tempo.samples_to_beats(self.pattern_cursor),
            tempo_bpm: bpm,
            recording,
            count_in_remaining: state.count_in_remaining,
            master_peak: peak,
            load,
            xruns: self.xruns,
            overruns: self.overruns,
            session_generation: self.session.generation(),
            session_loaded: self.session_loaded,
        };
        shared
            .tel_play_pending
            .store(frame.play_pending, Ordering::Relaxed);
        shared
            .tel_pattern_beats
            .store(frame.pattern_playhead_beats, Ordering::Relaxed);
        shared.tel_tempo_bpm.store(bpm, Ordering::Relaxed);
        shared.tel_recording.store(recording, Ordering::Relaxed);
        shared
            .tel_count_in
            .store(frame.count_in_remaining, Ordering::Relaxed);
        shared
            .tel_device_position
            .store(frame.device_position, Ordering::Relaxed);
        shared.tel_frames.store(frames, Ordering::Relaxed);
        let voices = u32::try_from(self.session.active_pattern_voices()).unwrap_or(u32::MAX);
        shared.pattern_voices.store(voices, Ordering::Relaxed);
        // Last: a reader that sees this block count sees every value above of this block (or
        // a newer one).
        shared.blocks.store(self.block_index, Ordering::Release);
        if self.telemetry.push(frame).is_err() {
            shared.dropped_telemetry.fetch_add(1, Ordering::Relaxed);
        }
        // The commands of this block show in what was just published.
        shared.applying.store(false, Ordering::Release);
    }
}

/// The note-off a lane preview release sends.
fn lane_note_off(key: LaneKey) -> EventBody {
    EventBody::NoteOff {
        channel: key.2,
        key: key.3,
        velocity: 0.0,
        note_id: -1,
    }
}

/// Length of a pattern of 16 steps (legacy default) in beats.
const DEFAULT_PATTERN_BEATS: f64 = 4.0;

/// Seconds the engine must be stopped, idle and silent before the session graph rests.
pub const IDLE_AFTER_SECONDS: f64 = 3.0;
/// Peak under which an output counts as silent (-100 dBFS).
const IDLE_SILENCE: f32 = 1.0e-5;

/// Seconds a command or a wake request runs a resting graph ([`IdleGate::nudge`]): long
/// enough for a changed parameter to settle and a generator to start (a generator that then
/// sounds keeps the graph awake through its output).
pub const IDLE_NUDGE_SECONDS: f64 = 0.05;

/// What woke the session graph ([`EngineShared::wake_sources`]).
pub mod wake_source {
    /// A command arrived (nudge only: [`super::IDLE_NUDGE_SECONDS`]).
    pub const COMMAND: u32 = 1 << 0;
    /// [`super::EngineShared::wake`] (nudge only).
    pub const WAKE_REQUEST: u32 = 1 << 1;
    /// An editor wake flag of a track or lane.
    pub const EDITOR: u32 = 1 << 2;
    /// The transport rolls (or a count-in, pre-roll).
    pub const ROLLING: u32 = 1 << 3;
    /// Live MIDI reached the block.
    pub const LIVE_MIDI: u32 = 1 << 4;
    /// Live pattern-lane notes.
    pub const LIVE_LANES: u32 = 1 << 5;
    /// Live notes held (note-on without its note-off).
    pub const HELD_NOTES: u32 = 1 << 6;
    /// An audition voice plays or fades out.
    pub const AUDITION: u32 = 1 << 7;
    /// A loopback probe runs.
    pub const LOOPBACK: u32 = 1 << 8;
    /// A looper is busy.
    pub const LOOPERS: u32 = 1 << 9;
    /// The recorder captures.
    pub const RECORDING: u32 = 1 << 10;
    /// A track monitors the device input.
    pub const MONITORING: u32 = 1 << 11;
    /// The Clip Stage or a looper fed a track, or a live input sits in the plan.
    pub const FED: u32 = 1 << 12;
    /// An output (or the master) was above the silence floor: tails ring out.
    pub const LOUD: u32 = 1 << 13;
    /// A hosted plug-in's parameter edit waits for a block to reach its audio side (nudge
    /// only: [`super::IDLE_NUDGE_SECONDS`]; [`crate::session::SessionDesc::host_edit_wakes`]).
    pub const HOST_EDIT: u32 = 1 << 14;
}

fn nudge_frames(sample_rate: f64) -> u64 {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a fraction of a second of frames"
    )]
    let frames = (IDLE_NUDGE_SECONDS * sample_rate.max(1.0)) as u64;
    frames
}

fn idle_frames(sample_rate: f64) -> u64 {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a few seconds of frames"
    )]
    let frames = (IDLE_AFTER_SECONDS * sample_rate.max(1.0)) as u64;
    frames
}

/// The highest sample of the first `frames` frames over every channel.
fn output_peak(output: &AudioView<'_>, frames: usize) -> f32 {
    (0..output.num_channels())
        .filter_map(|ch| output.get_channel(ch))
        .map(|c| {
            c.iter()
                .take(frames)
                .fold(0.0f32, |acc, s| acc.max(s.abs()))
        })
        .fold(0.0, f32::max)
}

/// Idle gating (1.x: a stopped transport does not run every
/// plug-in). The session graph rests once the transport is stopped, nothing that may make
/// sound is active and every output stayed silent for [`IDLE_AFTER_SECONDS`]; tails ring out
/// first. Anything active wakes it on the same block.
#[derive(Debug, Default)]
struct IdleGate {
    /// Frames since the last sound or activity.
    quiet_frames: u64,
    /// The graph rests.
    asleep: bool,
    /// A command arrived since the last block.
    poked: bool,
    /// The Clip Stage or a looper handed a track audio in this segment.
    fed: bool,
    /// Live notes started and not yet ended (note-ons minus note-offs, all tracks): a held
    /// note keeps the graph awake even while it is silent (slow attack, gated patch, late
    /// sample start). An all-notes-off or all-sound-off controller clears it.
    held: u32,
    /// [`wake_source`] bits seen in the current block.
    sources: u32,
}

impl IdleGate {
    /// Counts a live MIDI event towards [`Self::held`].
    fn count_note(&mut self, body: &EventBody) {
        match *body {
            EventBody::NoteOn { velocity, .. } if velocity > 0.0 => {
                self.held = self.held.saturating_add(1);
            }
            EventBody::NoteOn { .. } | EventBody::NoteOff { .. } | EventBody::NoteChoke { .. } => {
                self.held = self.held.saturating_sub(1);
            }
            EventBody::ControlChange {
                controller: 120 | 123,
                ..
            } => self.held = 0,
            _ => {}
        }
    }

    fn wake(&mut self) {
        self.quiet_frames = 0;
        self.asleep = false;
    }

    /// Runs the graph without restarting the full wait: a resting graph runs for `hold`
    /// frames, an awake one keeps its count.
    fn nudge(&mut self, hold: u64, limit: u64) {
        self.asleep = false;
        self.quiet_frames = self.quiet_frames.min(limit.saturating_sub(hold));
    }

    /// Counts a finished block; `true` when the graph falls asleep with it.
    fn settle(&mut self, loud: bool, frames: u32, limit: u64) -> bool {
        if loud {
            self.wake();
            return false;
        }
        self.quiet_frames = self.quiet_frames.saturating_add(u64::from(frames));
        if !self.asleep && self.quiet_frames >= limit {
            self.asleep = true;
            return true;
        }
        false
    }
}

impl AudioCallback for Engine {
    fn process(&mut self, io: &mut AudioIo<'_>) {
        let time = io.time;
        let frames = io.frames;
        let input = io.input;
        self.run_device_block(frames, input, io.output.reborrow(), time);
    }
}

impl EngineHandle {
    /// Queues a command for the next block. Frees returned garbage first. Never blocks.
    pub fn send(&mut self, command: Command) -> Result<(), SendError> {
        self.collect_garbage();
        self.commands.push(command).map_err(SendError::Full)
    }

    /// Sends a compiled session and, on success, tells `compiler` which inserts now run in the
    /// engine (so the next compile reuses them).
    pub fn send_session(
        &mut self,
        compiler: &mut SessionCompiler,
        plan: Box<SessionPlan>,
    ) -> Result<(), SendError> {
        let inserts = plan.insert_ids();
        self.send(Command::SetSession(plan))?;
        compiler.commit(inserts);
        Ok(())
    }

    /// Shorthand for [`Command::Transport`].
    pub fn transport(&mut self, command: TransportCommand) -> Result<(), SendError> {
        self.send(Command::Transport(command))
    }

    /// Replaces the pattern set of the running session ([`Command::SetPatternSet`]): the next
    /// block plays the new patterns, without a session build or compile. Use it for edits that
    /// change nothing but the patterns' contents.
    ///
    /// # Errors
    /// The command queue is full.
    pub fn send_patterns(&mut self, set: Arc<PatternSetSnapshot>) -> Result<(), SendError> {
        self.send(Command::SetPatternSet(set))
    }

    /// Hands a Clip Stage player to the engine (see [`crate::stage`]). It takes over what the
    /// current player plays; the replaced player comes back to be freed here. To empty the
    /// stage send a player without slots: its columns stop and their notes end.
    ///
    /// # Errors
    /// The command queue is full.
    pub fn set_stage(&mut self, stage: Box<StageRt>) -> Result<(), SendError> {
        self.send(Command::SetStage(stage))
    }

    /// Loads `source` (decoded and resampled to [`Self::sample_rate`] on the control side) as
    /// the reference of the A/B, or removes it with `None`. Switch A/B, the gain,
    /// the offset and the loop through [`EngineShared::reference`]. Clear it when the project
    /// is closed or replaced, and send it again (resampled to the new rate) to a new engine
    /// after a device change.
    ///
    /// # Errors
    /// The reference is too long or not at the engine's rate (nothing is sent), or the
    /// command queue is full.
    pub fn set_reference(
        &mut self,
        source: Option<Arc<AuditionSource>>,
    ) -> Result<(), SetReferenceError> {
        let voice = source
            .map(|source| crate::reference::ReferenceVoice::new(source, self.sample_rate))
            .transpose()
            .map_err(SetReferenceError::Refused)?;
        self.send(Command::SetReference(voice.map(Box::new)))
            .map_err(SetReferenceError::Queue)
    }

    /// Builds a Clip Stage player for this engine: [`StageRt::new`] with the engine's sample
    /// rate and block size.
    #[must_use]
    pub fn stage_player(
        &self,
        content: &crate::stage::StageContentDesc,
        view: &crate::stage::StageView,
    ) -> Box<StageRt> {
        StageRt::new(
            content,
            view,
            self.sample_rate,
            self.max_block_frames as usize,
        )
    }

    /// Sends a request to the Clip Stage player; it is handled at the start of the next
    /// block. Without a player nothing happens.
    ///
    /// # Errors
    /// The command queue is full.
    pub fn stage_request(&mut self, request: StageRequest) -> Result<(), SendError> {
        self.send(Command::Stage(request))
    }

    /// Engine sample rate.
    pub fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    /// Largest block the engine processes in one piece ([`EngineConfig::max_block_frames`]):
    /// what a plan for this engine must be compiled for.
    pub fn max_block_frames(&self) -> u32 {
        self.max_block_frames
    }

    /// The next object the engine returned, for a caller that wants to look at it or drop it
    /// at a place of its own choosing (a plan with lent plug-in processors, on the plug-in
    /// main thread). [`collect_garbage`](Self::collect_garbage) drops them all at once.
    pub fn take_garbage(&mut self) -> Option<Garbage> {
        self.pop_garbage()
    }

    /// The next returned object. Finished looper layers stay with the handle (they are how
    /// [`looper_audio`](Self::looper_audio) and [`looper_notes`](Self::looper_notes) read a
    /// loop); everything else is the caller's to drop.
    fn pop_garbage(&mut self) -> Option<Garbage> {
        loop {
            match self.garbage.pop()? {
                Garbage::LoopLayer {
                    looper,
                    finished,
                    layer,
                } => self.loopers.receive(usize::from(looper), finished, layer),
                Garbage::Loopback(probe) => self.loopback = LoopbackSlot::Returned(probe),
                other => return Some(other),
            }
        }
    }

    /// The view of the engine's live loopers ([`crate::looper`]): what each one does, for the
    /// UI. Cheap to clone and to read from any thread.
    #[must_use]
    pub fn looper_view(&self) -> LooperView {
        self.loopers.view().clone()
    }

    /// Arms a live loop on `setup.track`: recording starts on the next bar line once the
    /// transport rolls, lasts `bars` bars and then plays (see [`crate::looper`]). The looper
    /// of that track is used (its loop is dropped), else the first free one. Returns the
    /// looper's index. Allocates the loop's first layers here.
    ///
    /// # Errors
    /// See [`LooperError`].
    pub fn looper_arm(&mut self, setup: &LooperSetup) -> Result<usize, LooperError> {
        self.collect_garbage();
        let (armed, rt) = self.loopers.prepare(setup, self.sample_rate)?;
        let looper = u8::try_from(armed.index).unwrap_or(u8::MAX);
        self.commands
            .push(Command::LooperArm { looper, rt })
            .map_err(|_| LooperError::QueueFull)?;
        self.loopers.commit(&armed);
        Ok(armed.index)
    }

    /// Sends `request` to the looper of `track`; it is handled at the start of the next
    /// block. `Ok(false)` when the track has no looper, or for an overdub the loop cannot
    /// take now (it neither plays nor is stopped, or all its layers are in use). An overdub
    /// allocates the layer of the overdub after it here.
    ///
    /// # Errors
    /// The command queue is full.
    pub fn looper_request(
        &mut self,
        track: TrackId,
        request: LooperRequest,
    ) -> Result<bool, SendError> {
        self.collect_garbage();
        let Some(index) = self.loopers.index_of(track) else {
            return Ok(false);
        };
        // A spare layer that could not be sent earlier goes first.
        self.send_looper_spare(index);
        if request == LooperRequest::Overdub {
            let status = self.loopers.view().looper(index);
            if !matches!(status.state, LooperState::Playing | LooperState::Stopped)
                || status.active_layers >= LOOPER_LAYERS
            {
                return Ok(false);
            }
        }
        self.commands
            .push(Command::Looper {
                looper: u8::try_from(index).unwrap_or(u8::MAX),
                generation: self.loopers.generation(index),
                request,
            })
            .map_err(SendError::Full)?;
        match request {
            LooperRequest::Clear => self.loopers.clear(index),
            LooperRequest::Overdub => {
                self.loopers.owes_spare(index, Some(true));
                self.send_looper_spare(index);
            }
            _ => {}
        }
        Ok(true)
    }

    fn send_looper_spare(&mut self, index: usize) {
        if !self.loopers.owes_spare(index, None) {
            return;
        }
        let Some(layer) = self.loopers.layer(index) else {
            return;
        };
        let sent = self.commands.push(Command::LooperLayer {
            looper: u8::try_from(index).unwrap_or(u8::MAX),
            generation: self.loopers.generation(index),
            layer,
        });
        if sent.is_ok() {
            self.loopers.owes_spare(index, Some(false));
        }
    }

    /// The finished audio loop of `track`: its sounding layers summed, one loop long, with
    /// its sample rate, length in beats and the beat it started on. `None` when the track
    /// has no audio loop or the loop is not finished (it waits, records or overdubs, or a
    /// layer that ended early is still being completed: ask again).
    pub fn looper_audio(&mut self, track: TrackId) -> Option<LoopAudio> {
        self.collect_garbage();
        let index = self.loopers.index_of(track)?;
        self.loopers.audio(index)
    }

    /// The notes of the finished MIDI loop of `track`. `None` when the track has no MIDI
    /// loop or the loop is not finished.
    pub fn looper_notes(&mut self, track: TrackId) -> Option<LoopNotes> {
        self.collect_garbage();
        let index = self.loopers.index_of(track)?;
        self.loopers.notes(index)
    }

    /// Starts a preview of `source` on top of the mix, replacing the current preview (which
    /// fades out). The audio must be decoded already; nothing is loaded on the audio thread.
    /// The voice starts with the next processed block.
    ///
    /// # Errors
    /// The command queue is full.
    pub fn start_audition(
        &mut self,
        source: Arc<AuditionSource>,
        params: &AuditionParams,
    ) -> Result<(), SendError> {
        let voice = AuditionVoice::new(source, params, self.sample_rate);
        self.send(Command::StartAudition(Box::new(voice)))
    }

    /// [`start_audition`](Self::start_audition) for a tempo-matched preview that keeps its
    /// pitch (the browser's SYNC preview): `params.speed` is how fast the sound runs through,
    /// its pitch stays its own ([`AuditionVoice::tempo_matched`], grain stretcher). The voice
    /// is built here, on the control side.
    ///
    /// # Errors
    /// The command queue is full.
    pub fn start_audition_pitch_locked(
        &mut self,
        source: Arc<AuditionSource>,
        params: &AuditionParams,
    ) -> Result<(), SendError> {
        let voice = AuditionVoice::tempo_matched(source, params, self.sample_rate);
        self.send(Command::StartAudition(Box::new(voice)))
    }

    /// [`start_audition`](Self::start_audition) for a part of `source`, optionally looped
    /// (the spectral editor's playback of its document or of a preview render). To move the
    /// playhead, start again from the new position.
    ///
    /// # Errors
    /// The command queue is full.
    pub fn start_region_preview(
        &mut self,
        source: Arc<AuditionSource>,
        params: &AuditionParams,
        region: &PreviewRegion,
    ) -> Result<(), SendError> {
        let voice = AuditionVoice::new(source, params, self.sample_rate).with_region(region);
        self.send(Command::StartAudition(Box::new(voice)))
    }

    /// Replaces the sounding region preview with `source` (another buffer of the same
    /// timeline: original, processed, delta, a rebuilt render) without a restart: the new
    /// voice takes over the old one's timeline position on the audio thread and the two
    /// crossfade briefly. `region.play_from_seconds` only matters when nothing sounds. The
    /// old voice comes back through the return queue (freed by
    /// [`collect_garbage`](Self::collect_garbage), never on the audio thread).
    ///
    /// # Errors
    /// The command queue is full.
    pub fn swap_region_preview(
        &mut self,
        source: Arc<AuditionSource>,
        params: &AuditionParams,
        region: &PreviewRegion,
    ) -> Result<(), SendError> {
        let voice = AuditionVoice::new(source, params, self.sample_rate)
            .with_region(region)
            .following();
        self.send(Command::StartAudition(Box::new(voice)))
    }

    /// Where the sounding preview reads, in seconds of its timeline
    /// ([`PreviewRegion::origin_seconds`]); `None` when none sounds. The audio thread's
    /// state as of its last block.
    pub fn audition_position(&self) -> Option<f64> {
        self.shared
            .audition_active
            .load(Ordering::Relaxed)
            .then(|| f64::from_bits(self.shared.audition_position.load(Ordering::Relaxed)))
    }

    /// The preview's state as of the audio thread's last block: the generation of the
    /// latest started voice, its timeline position (the last one reached once it ends) and
    /// whether it has finished (played out, stopped, or never started). A view compares the
    /// generation with the one it started to tell its own voice from a newer one.
    pub fn preview_status(&self) -> PreviewStatus {
        PreviewStatus {
            generation: self.shared.audition_generation.load(Ordering::Relaxed),
            position_seconds: f64::from_bits(self.shared.audition_position.load(Ordering::Relaxed)),
            finished: !self.shared.audition_active.load(Ordering::Relaxed),
        }
    }

    /// Fades the preview out (no effect when none sounds).
    ///
    /// # Errors
    /// The command queue is full.
    pub fn stop_audition(&mut self) -> Result<(), SendError> {
        self.send(Command::StopAudition)
    }

    /// [`start_region_preview`](Self::start_region_preview) with the sample editor's
    /// envelope, LFO, filter and pan on the voice ([`AuditionShaping`], legacy editor
    /// audition).
    ///
    /// # Errors
    /// The command queue is full.
    pub fn start_shaped_region_preview(
        &mut self,
        source: Arc<AuditionSource>,
        params: &AuditionParams,
        region: &PreviewRegion,
        shaping: &AuditionShaping,
    ) -> Result<(), SendError> {
        let voice = AuditionVoice::new(source, params, self.sample_rate)
            .with_region(region)
            .shaped(shaping);
        self.send(Command::StartAudition(Box::new(voice)))
    }

    /// Replaces the shaping of the preview started with `generation`
    /// ([`AuditionParams::generation`]) while it plays: the playhead stays (legacy live knob
    /// changes). A newer preview, started by another view, is left alone.
    ///
    /// # Errors
    /// The command queue is full.
    pub fn shape_preview(
        &mut self,
        generation: u64,
        shaping: &AuditionShaping,
    ) -> Result<(), SendError> {
        self.send(Command::ShapeAudition {
            generation,
            shaping: *shaping,
        })
    }

    /// Fades out the preview started with `generation` only: a view that no longer owns the
    /// preview cannot stop a newer one (legacy owner tokens).
    ///
    /// # Errors
    /// The command queue is full.
    pub fn stop_preview(&mut self, generation: u64) -> Result<(), SendError> {
        self.send(Command::StopAuditionOf(generation))
    }

    /// Moves the macro knob `source_id` of the running session's modulation to `value`
    /// (0..=1); the modulated parameters follow from the next block, without a recompile.
    ///
    /// # Errors
    /// The command queue is full.
    pub fn set_macro(&mut self, source_id: u32, value: f32) -> Result<(), SendError> {
        self.send(Command::SetMacro { source_id, value })
    }

    /// Publishes `value` for the external modulation sources with `key` (an Energy Follower
    /// plug-in's output) in the running session.
    ///
    /// # Errors
    /// The command queue is full.
    pub fn publish_modulation(&mut self, key: u64, value: f32) -> Result<(), SendError> {
        self.send(Command::PublishModulation { key, value })
    }

    /// Generation of the preview that is sounding, `None` when none is. This is the audio
    /// thread's state as of its last block: right after
    /// [`start_audition`](Self::start_audition) it still shows the state before the start.
    pub fn audition(&self) -> Option<u64> {
        self.shared
            .audition_active
            .load(Ordering::Relaxed)
            .then(|| self.shared.audition_generation.load(Ordering::Relaxed))
    }

    /// Commands queued but not yet applied. A Play the engine holds back while the streamed
    /// clips under the playhead load ([`Telemetry::play_pending`]) counts as one: the
    /// transport starts on its own when the wait ends, so a UI that follows the transport
    /// only while something is on its way must keep watching.
    pub fn pending_commands(&self) -> usize {
        // A command the audio thread took but whose block is not published yet is still on
        // its way: the telemetry read now does not show it.
        self.commands.capacity() - self.commands.free_slots()
            + usize::from(self.shared.applying.load(Ordering::Acquire))
            + usize::from(self.shared.tel_play_pending.load(Ordering::Relaxed))
    }

    /// Drops everything the engine returned. Returns the number of objects freed.
    pub fn collect_garbage(&mut self) -> usize {
        // A Translation Check monitor that found the queue full goes in now.
        if let Some(monitor) = self.translation_pending.take()
            && let Err(Command::SetTranslationCheck(monitor)) =
                self.commands.push(Command::SetTranslationCheck(monitor))
        {
            self.translation_pending = Some(monitor);
        }
        let mut freed = 0;
        while let Some(item) = self.pop_garbage() {
            drop(item);
            freed += 1;
        }
        freed
    }

    /// Calls `f` for every queued telemetry frame (oldest first) and frees garbage.
    pub fn drain_telemetry(&mut self, mut f: impl FnMut(&Telemetry)) {
        self.collect_garbage();
        while let Some(frame) = self.telemetry.pop() {
            f(&frame);
            // A frame queued before the newest block [`poll`](Self::poll) already reported
            // does not take the state back.
            if self
                .latest
                .is_none_or(|latest| frame.block_index >= latest.block_index)
            {
                self.latest = Some(frame);
            }
        }
    }

    /// Drains telemetry and returns the most recent frame (if any block was processed).
    ///
    /// The frame is the newest block's even when the telemetry queue was full and dropped
    /// it (a UI that does not poll while stopped fills it in seconds): the engine also
    /// publishes every field through atomics, and a block newer than the last frame drained
    /// is read from there.
    pub fn poll(&mut self) -> Option<Telemetry> {
        self.drain_telemetry(|_| {});
        let blocks = self.shared.blocks.load(Ordering::Acquire);
        if blocks > 0 && self.latest.is_none_or(|latest| latest.block_index < blocks) {
            self.latest = Some(self.shared.telemetry(blocks));
        }
        self.latest
    }

    /// Drops the engine's meters to zero. Call it when the audio device stops: the published master
    /// and output levels read zero at once, and
    /// the audio thread clears its held levels (output tap, tracks, cue mixes) at its next
    /// block, so a restarted stream does not release a level from before the stop. Track and
    /// cue levels read through a [`MeterBank`](crate::plan::MeterBank) drop at once with
    /// [`MeterBank::clear_levels`](crate::plan::MeterBank::clear_levels).
    pub fn reset_meters(&self) {
        self.shared.reset_meters();
    }

    /// Starts a loopback latency measure on the running device ([`crate::loopback`]): the
    /// engine fades its output out, plays four clicks at -12 dBFS on every output and records
    /// the first input for about two seconds. Connect an output to an input first. Poll the
    /// result with [`poll_loopback`](Self::poll_loopback). Allocates the probe here.
    ///
    /// # Errors
    /// [`LoopbackError::AlreadyRunning`], [`LoopbackError::TransportRunning`] (also while
    /// counting in), [`LoopbackError::Recording`] or [`LoopbackError::QueueFull`]; nothing
    /// starts then. The audio thread checks the same again.
    pub fn start_loopback(&mut self) -> Result<(), LoopbackError> {
        if matches!(self.loopback, LoopbackSlot::Measuring) {
            return Err(LoopbackError::AlreadyRunning);
        }
        if self.shared.play_state() != PlayState::Stopped {
            return Err(LoopbackError::TransportRunning);
        }
        if self.latest.is_some_and(|t| t.recording) {
            return Err(LoopbackError::Recording);
        }
        let probe = LoopbackProbe::new(self.sample_rate);
        self.commands
            .push(Command::StartLoopback(probe))
            .map_err(|_| LoopbackError::QueueFull)?;
        self.loopback = LoopbackSlot::Measuring;
        Ok(())
    }

    /// Where the loopback measure stands; a finished one is handed out once (the analysis
    /// runs here, on the calling thread). The probe comes back with the engine's other
    /// returned objects, so it arrives once those are drained
    /// ([`collect_garbage`](Self::collect_garbage), [`poll`](Self::poll),
    /// [`take_garbage`](Self::take_garbage)), as an engine owner does every frame anyway.
    pub fn poll_loopback(&mut self) -> LoopbackPoll {
        match core::mem::replace(&mut self.loopback, LoopbackSlot::Idle) {
            LoopbackSlot::Idle => LoopbackPoll::Idle,
            LoopbackSlot::Measuring => {
                self.loopback = LoopbackSlot::Measuring;
                LoopbackPoll::Measuring
            }
            LoopbackSlot::Returned(probe) => LoopbackPoll::Finished(probe.result()),
        }
    }

    /// Ends the running loopback measure early; [`poll_loopback`](Self::poll_loopback) then
    /// reports [`LoopbackError::Cancelled`]. Nothing happens without a running measure.
    pub fn cancel_loopback(&mut self) {
        if matches!(self.loopback, LoopbackSlot::Measuring) {
            let _ = self.commands.push(Command::StopLoopback);
        }
    }

    /// Sounding pattern voices (sample and synth voices of every track's pattern player,
    /// release tails, layers and lane previews included) as of the last processed block; 0
    /// before the first block. Any thread, lock-free: one relaxed atomic load the audio
    /// thread stores once per block. A stopped transport with no preview and no held note
    /// drops to 0 once the release tails end; a count that stays above 0 is a leaked voice.
    pub fn active_voices(&self) -> u32 {
        self.shared.pattern_voices.load(Ordering::Relaxed)
    }

    /// Plug-in delay on the way into the master bus of the running session, in frames
    /// ([`SessionPlan::master_input_latency`]): with the device's round trip, how much a
    /// recording at the device input must be shifted. 0 before the first block.
    pub fn master_input_latency(&self) -> u32 {
        self.shared.master_input_latency.load(Ordering::Relaxed)
    }

    /// The highest sample peak (linear) of the running device's input channels since the last
    /// call, then starts again from 0: a live input level for a meter polled from the UI
    /// thread (an Audio Settings input meter), whether or not anything records. 0 without
    /// input channels or before the first block.
    pub fn take_input_peak(&self) -> f32 {
        self.shared.input_peak.swap(0.0, Ordering::Relaxed)
    }

    /// Sets the Main and Phones monitor routes (output pairs, gains, mutes); heard from the
    /// next block. Which routes reach a device output is published in
    /// [`EngineShared::control_room`].
    pub fn set_control_room(&self, config: crate::control_room::ControlRoomConfig) {
        self.shared.control_room.set(config);
    }

    /// Switches the retrospective audio record of the picked device inputs
    /// ([`set_retro_audio_inputs`](Self::set_retro_audio_inputs), the first two by default) on
    /// with a history of `seconds` (clamped to `1..=600`), or off with `seconds <= 0`.
    /// Allocates the history here (`seconds * sample rate * 8` bytes); the engine starts
    /// writing it at its next block and the ring it replaces comes back as
    /// [`Garbage::RetroAudio`].
    ///
    /// # Errors
    /// The command queue is full (the record stays as it was).
    pub fn set_retro_audio(&mut self, seconds: f64) -> Result<(), SendError> {
        let ring = RetroAudioRing::new(seconds, self.sample_rate).map(Arc::new);
        if let Some(ring) = ring.as_deref() {
            ring.set_inputs(self.retro_inputs.0, self.retro_inputs.1);
        }
        self.send(Command::SetRetroAudio(ring.clone()))?;
        self.retro_audio = ring;
        Ok(())
    }

    /// Picks the device inputs the retrospective audio record keeps: `left`, and `right`
    /// (`None`: mono, `left` on both sides), e.g. the input of the armed audio track. Takes
    /// effect from the engine's next block without a command (lock-free) and stays picked
    /// for a history switched on later. The history kept so far stays as it was.
    pub fn set_retro_audio_inputs(&mut self, left: u16, right: Option<u16>) {
        self.retro_inputs = (left, right);
        if let Some(ring) = self.retro_audio.as_deref() {
            ring.set_inputs(left, right);
        }
    }

    /// The device inputs the retrospective audio record keeps
    /// ([`set_retro_audio_inputs`](Self::set_retro_audio_inputs)).
    pub const fn retro_audio_inputs(&self) -> (u16, Option<u16>) {
        self.retro_inputs
    }

    /// The retrospective audio record, while it is on.
    pub fn retro_audio(&self) -> Option<&Arc<RetroAudioRing>> {
        self.retro_audio.as_ref()
    }

    /// Switches the history of the final stereo output on with `seconds` of audio (clamped
    /// to `1..=600`), or off with `seconds <= 0`: the engine writes every device block into
    /// it exactly as it leaves for the device (where the output level tap measures it), for
    /// the spectrum analyser. Allocates the history here; the ring it replaces comes back as
    /// [`Garbage::RetroAudio`]. Read it with [`RetroAudioRing::capture`].
    ///
    /// # Errors
    /// The command queue is full (the history stays as it was).
    pub fn set_output_history(&mut self, seconds: f64) -> Result<(), SendError> {
        let ring = RetroAudioRing::new(seconds, self.sample_rate).map(Arc::new);
        self.send(Command::SetOutputHistory(ring.clone()))?;
        self.output_history = ring;
        Ok(())
    }

    /// The output history, while it is on: the master output as it leaves for the device
    /// (before the Translation Check monitor). Hand a clone of the `Arc` to a reader thread;
    /// [`RetroAudioRing::copy_newest`] reads it every UI tick without allocating.
    pub fn output_history(&self) -> Option<&Arc<RetroAudioRing>> {
        self.output_history.as_ref()
    }

    /// Copies the newest `seconds` of the retrospective audio record
    /// ([`RetroAudioRing::capture`]): `None` when it is off, holds too little, or the audio
    /// thread overtook the copy (try again). Allocates the copy.
    pub fn capture_retro_audio(&self, seconds: f64) -> Option<RetroAudio> {
        self.retro_audio.as_ref()?.capture(seconds)
    }

    /// The retrospective MIDI record ([`EngineShared::retro_midi`]); messages enter it through
    /// [`LiveMidiSender::keep_retro`].
    pub fn retro_midi(&self) -> &RetroMidiRing {
        self.shared.retro_midi()
    }

    /// The development capture of this engine's device output, when
    /// [`OUTPUT_CAPTURE_ENV`](crate::output_capture::OUTPUT_CAPTURE_ENV) asked for one: file,
    /// frames written and frames dropped.
    #[cfg(any(debug_assertions, test, feature = "output-capture"))]
    pub fn output_capture_status(&self) -> Option<crate::output_capture::OutputCaptureStatus> {
        self.output_capture
            .capture
            .as_ref()
            .map(crate::output_capture::OutputCapture::status)
    }

    /// Monitoring switches of the shared capture tap ([`CaptureMonitor::set`]): set them after
    /// [`attach_capture`](Self::attach_capture) as the capture plan says;
    /// [`detach_capture`](Self::detach_capture) turns them back to Off.
    pub fn capture_monitor(&self) -> &Arc<CaptureMonitor> {
        &self.capture_monitor
    }

    /// The master loudness meter ([`crate::loudness`]): read its
    /// [`snapshot`](crate::loudness::MasterLoudness::snapshot) at the display rate, reset and
    /// pause it from the control side. Lock-free; the engine measures only in real time (an
    /// offline engine's snapshot stays empty).
    pub fn master_loudness(&self) -> &Arc<crate::loudness::MasterLoudness> {
        &self.master_loudness
    }

    /// Switches the live voice input on with the device inputs `left` and `right` (`None`:
    /// mono), or off with `None`: a one second ring the engine writes from its next block, for
    /// a reader off the audio thread (Mic to MIDI's live mode). The ring is returned; the one
    /// it replaces comes back as [`Garbage::RetroAudio`].
    ///
    /// # Errors
    /// The command queue is full (the input stays as it was).
    pub fn set_voice_input(
        &mut self,
        inputs: Option<(u16, Option<u16>)>,
    ) -> Result<Option<Arc<RetroAudioRing>>, SendError> {
        let ring = inputs.and_then(|(left, right)| {
            let ring = RetroAudioRing::new(1.0, self.sample_rate).map(Arc::new)?;
            ring.set_inputs(left, right);
            Some(ring)
        });
        self.send(Command::SetVoiceInput(ring.clone()))?;
        self.voice_input.clone_from(&ring);
        Ok(ring)
    }

    /// The live voice input that is on ([`set_voice_input`](Self::set_voice_input)).
    #[must_use]
    pub fn voice_input(&self) -> Option<&Arc<RetroAudioRing>> {
        self.voice_input.as_ref()
    }

    /// Attaches a capture session from [`plan_capture`](crate::record::capture::plan_capture)
    /// to the engine's capture tap at the next block. Keep a reference to read and
    /// [`build`](crate::record::capture::build) it. While another session is attached this
    /// one comes back as [`Garbage::Rejected`].
    ///
    /// # Errors
    /// The command queue is full.
    pub fn attach_capture(&mut self, session: Arc<CaptureSession>) -> Result<(), SendError> {
        self.send(Command::AttachCapture(session))
    }

    /// Detaches the capture session at the next block; it comes back as
    /// [`Garbage::Capture`] (the audio thread never frees it). Monitoring switches to Off
    /// (level and inputs are kept), as the legacy recorder's `finish` does when a recording
    /// ends or is cancelled.
    ///
    /// # Errors
    /// The command queue is full (monitoring is left as it was).
    pub fn detach_capture(&mut self) -> Result<(), SendError> {
        self.send(Command::DetachCapture)?;
        self.capture_monitor.switch_off();
        Ok(())
    }

    /// Hands the MIDI clock generator to the engine (see [`crate::sync_clock`]; `None` takes
    /// it away): from the next block the engine runs it once per device callback, after the
    /// transport advanced, and queues the timed clock messages for the shell's MIDI output
    /// thread, which forwards them from its
    /// [`SyncClockReceiver`](crate::sync_clock::SyncClockReceiver). The replaced generator
    /// comes back as [`Garbage::SyncClock`]. Set the stream's output latency with
    /// [`set_output_latency`](Self::set_output_latency).
    ///
    /// # Errors
    /// The command queue is full.
    pub fn set_sync_clock(&mut self, clock: Option<SyncClockOut>) -> Result<(), SendError> {
        self.send(Command::SetSyncClock(clock.map(Box::new)))
    }

    /// The driver-reported output latency of the running stream, in frames
    /// (`StreamInfo::output_latency_frames`); set it on every stream open. The MIDI clock out
    /// stamps its messages that much later. Heard from the next block.
    pub fn set_output_latency(&self, frames: u32) {
        self.shared
            .output_latency_frames
            .store(frames, Ordering::Relaxed);
    }

    /// Latest-value atomics.
    pub fn shared(&self) -> &Arc<EngineShared> {
        &self.shared
    }
}

/// Appends the first two channels of `view` (a mono view feeds both sides, an empty one
/// writes silence) to an audio history. Real-time safe.
fn write_history(ring: &RetroAudioRing, view: &AudioView<'_>, frames: usize, sample_rate: f64) {
    let mut channels: [&[f32]; 2] = [&[], &[]];
    let mut count = 0;
    for (slot, index) in channels.iter_mut().zip(0..view.num_channels()) {
        if let Some(channel) = view.get_channel(index) {
            *slot = channel;
            count += 1;
        }
    }
    ring.write(&channels[..count], frames, sample_rate);
}

/// Hands what the Clip Stage plays to the tracks of the running plan.
struct StageSink<'a> {
    plan: &'a mut SessionPlan,
    /// Live MIDI inboxes of the plan hold events (they are emptied before the next segment).
    live: &'a mut bool,
    /// Audio reached a track (idle gating wakes).
    fed: &'a mut bool,
}

impl StageOutput for StageSink<'_> {
    fn audio(&mut self, track: TrackId, offset: usize, audio: &AudioView<'_>) {
        self.plan.add_direct_input(track, offset, audio);
        *self.fed = true;
    }

    fn midi(&mut self, track: TrackId, event: Event) {
        *self.live |= self.plan.push_live_midi(track, event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine(max_block: u32) -> (Engine, EngineHandle) {
        Engine::new(EngineConfig {
            max_block_frames: max_block,
            ..EngineConfig::default()
        })
    }

    fn run(engine: &mut Engine, frames: u32) -> AudioBuffer {
        let mut out = AudioBuffer::new(2, frames as usize);
        out.view_mut().fill(9.0);
        engine.run_device_block(
            frames,
            AudioView::empty(),
            out.view_mut(),
            StreamTime::default(),
        );
        out
    }

    fn tone(frames: usize) -> Arc<AuditionSource> {
        Arc::new(
            AuditionSource::new(vec![vec![0.5; frames], vec![0.25; frames]], 48_000.0).unwrap(),
        )
    }

    /// Notes the running clock of every call.
    struct ClockProbe(Arc<std::sync::Mutex<Vec<(u64, u32)>>>);

    impl hyperion_core::Processor for ClockProbe {
        fn prepare(
            &mut self,
            _: &hyperion_core::PrepareInfo,
        ) -> Result<(), hyperion_core::ProcessorError> {
            Ok(())
        }

        fn process(
            &mut self,
            ctx: &mut hyperion_core::ProcessContext<'_, '_>,
        ) -> hyperion_core::ProcessStatus {
            if let Ok(mut seen) = self.0.lock() {
                seen.push((ctx.transport.continuous_frames, ctx.frames));
            }
            hyperion_core::ProcessStatus::Continue
        }
    }

    /// A device block longer than the engine's own is played in pieces: the running clock that
    /// plug-ins read goes on through them, stopped and rolling.
    #[test]
    fn the_running_clock_goes_on_inside_a_long_device_block() {
        use crate::session::{
            IdleSkip, InsertDesc, InsertId, InsertSource, RouteDesc, SessionDesc, TrackDesc,
            TrackKind,
        };
        for device in [512u32, 256, 700] {
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (mut e, mut h) = engine(256);
            let mut desc = SessionDesc::with_master();
            let mut track = TrackDesc::new(TrackId(1), TrackKind::Audio, "Track");
            let log = Arc::clone(&seen);
            track.inserts.push(InsertDesc {
                id: InsertId(5),
                source: InsertSource::Factory(Arc::new(move || {
                    Box::new(ClockProbe(Arc::clone(&log)))
                })),
                layout: hyperion_core::BusLayout::stereo_effect(),
                bypass: false,
                param_lanes: Vec::new(),
                mix: 1.0,
                midi_channel: 0,
                midi_out: false,
                idle: IdleSkip::NEVER,
            });
            desc.tracks.push(track);
            desc.routes.push(RouteDesc::audio(TrackId(1), TrackId(0)));
            let mut compiler = SessionCompiler::new();
            let plan = compiler
                .compile(
                    &desc,
                    &TempoMap::default(),
                    &crate::plan::PlanConfig::for_engine(e.config()),
                )
                .unwrap();
            h.send_session(&mut compiler, plan).unwrap();
            run(&mut e, device);
            h.transport(TransportCommand::Play).unwrap();
            for _ in 0..3 {
                run(&mut e, device);
            }
            let seen = seen.lock().unwrap();
            assert!(seen.len() >= 4);
            let mut next = seen[0].0;
            for (at, frames) in seen.iter() {
                assert_eq!(*at, next, "device block {device}: {seen:?}");
                next = at + u64::from(*frames);
            }
        }
    }

    #[test]
    #[allow(clippy::float_cmp, reason = "constant sources: the sums are exact")]
    fn audition_plays_on_top_of_a_stopped_transport() {
        let (mut e, mut h) = engine(64);
        assert_eq!(h.audition(), None);
        h.start_audition(
            tone(300),
            &AuditionParams {
                gain: 0.5,
                generation: 4,
                ..AuditionParams::default()
            },
        )
        .unwrap();
        // A 300-frame sound: its 6 ms (288 frames) fade-in under the 50 ms (2400 frames)
        // fade-out before its end.
        #[allow(clippy::cast_precision_loss, reason = "small frame numbers")]
        let edge = |k: usize| (k as f32 / 288.0).min(1.0) * ((300 - k) as f32 / 2400.0);
        let out = run(&mut e, 200);
        for k in 0..200 {
            assert!((out.channel(0)[k] - 0.25 * edge(k)).abs() < 1e-6, "{k}");
            assert!((out.channel(1)[k] - 0.125 * edge(k)).abs() < 1e-6, "{k}");
        }
        assert!(out.channel(0)[199] > 0.0);
        assert_eq!(h.audition(), Some(4));
        assert_eq!(h.poll().unwrap().play_state, PlayState::Stopped);
        // The sound ends inside the next block; the voice comes back to be freed here.
        let out = run(&mut e, 200);
        for k in 0..100 {
            assert!(
                (out.channel(0)[k] - 0.25 * edge(200 + k)).abs() < 1e-6,
                "{k}"
            );
        }
        assert!(out.channel(0)[99] > 0.0);
        assert!(out.channel(0)[100..].iter().all(|s| *s == 0.0));
        assert_eq!(h.audition(), None);
        assert_eq!(h.collect_garbage(), 1);
    }

    #[test]
    fn a_pitch_locked_audition_plays_through_the_engine() {
        let (mut e, mut h) = engine(256);
        // A constant 1 s sound at half tempo: it sounds after the fade-in and reports its
        // generation, then still sounds past where the plain voice would have ended.
        h.start_audition_pitch_locked(
            tone(48_000),
            &AuditionParams {
                speed: 0.5,
                generation: 9,
                ..AuditionParams::default()
            },
        )
        .unwrap();
        let out = run(&mut e, 512);
        assert!(out.channel(0)[300..].iter().any(|s| s.abs() > 0.1));
        assert_eq!(h.audition(), Some(9));
        for _ in 0..(60_000 / 512) {
            run(&mut e, 512);
        }
        assert_eq!(
            h.audition(),
            Some(9),
            "longer than the source at half tempo"
        );
    }

    #[test]
    #[allow(clippy::float_cmp, reason = "constant sources: the sums are exact")]
    fn audition_stop_and_replace_fade_out() {
        let (mut e, mut h) = engine(256);
        let params = |generation| AuditionParams {
            generation,
            ..AuditionParams::default()
        };
        h.start_audition(tone(100_000), &params(1)).unwrap();
        // Past the 288-frame fade-in.
        let out = run(&mut e, 512);
        assert!(out.channel(0)[0] == 0.0 && out.channel(0)[288..].iter().all(|s| *s == 0.5));
        // A second start: the first voice fades out (96 frames) under the new one fading in.
        h.start_audition(tone(100_000), &params(2)).unwrap();
        let out = run(&mut e, 512);
        assert_eq!(h.audition(), Some(2));
        assert!((out.channel(0)[0] - 0.5).abs() < 1e-6);
        assert!((out.channel(0)[96] - 0.5 * 96.0 / 288.0).abs() < 1e-6);
        assert!(out.channel(0)[288..].iter().all(|s| *s == 0.5));
        assert_eq!(h.collect_garbage(), 1);
        // Stop: a fade, then silence, and the voice is returned.
        h.stop_audition().unwrap();
        let out = run(&mut e, 256);
        assert!(out.channel(0)[0] == 0.5 && out.channel(0)[95] > 0.0);
        assert!(out.channel(0)[96..].iter().all(|s| *s == 0.0));
        assert_eq!(h.audition(), None);
        assert_eq!(h.collect_garbage(), 1);
        // Stopping again is harmless.
        h.stop_audition().unwrap();
        assert!(run(&mut e, 64).channel(0).iter().all(|s| *s == 0.0));
    }

    #[test]
    fn a_swapped_region_preview_keeps_the_playhead() {
        let (mut e, mut h) = engine(256);
        let region = PreviewRegion {
            start_seconds: 0.5,
            looping: true,
            ..PreviewRegion::default()
        };
        let params = |generation| AuditionParams {
            generation,
            ..AuditionParams::default()
        };
        assert!(h.preview_status().finished);
        h.start_region_preview(tone(100_000), &params(1), &region)
            .unwrap();
        let _ = run(&mut e, 4_800);
        let before = h.preview_status();
        assert!(!before.finished && before.generation == 1);
        h.swap_region_preview(tone(100_000), &params(2), &region)
            .unwrap();
        let _ = run(&mut e, 480);
        let after = h.preview_status();
        assert_eq!(after.generation, 2);
        // Continued from the old playhead (+10 ms), not restarted at the region start.
        assert!((after.position_seconds - before.position_seconds - 0.01).abs() < 1e-6);
        assert_eq!(h.collect_garbage(), 1);
        h.stop_audition().unwrap();
        let _ = run(&mut e, 256);
        assert!(h.preview_status().finished);
    }

    #[test]
    fn a_region_preview_that_plays_out_finishes_and_keeps_its_last_position() {
        for source_rate in [48_000.0, 44_100.0] {
            for end in [Some(1.2345), None] {
                let (mut e, mut h) = engine(256);
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "test sizes"
                )]
                let frames = (2.0 * source_rate) as usize;
                let source = Arc::new(
                    AuditionSource::new(vec![vec![0.5; frames], vec![0.25; frames]], source_rate)
                        .unwrap(),
                );
                let region = PreviewRegion {
                    start_seconds: 0.5,
                    end_seconds: end,
                    looping: false,
                    play_from_seconds: Some(0.5),
                    ..PreviewRegion::default()
                };
                let params = AuditionParams {
                    generation: 7,
                    ..AuditionParams::default()
                };
                h.start_region_preview(source, &params, &region).unwrap();
                let _ = run(&mut e, 256);
                assert!(!h.preview_status().finished);
                for _ in 0..(2 * 48_000 / 256) {
                    let _ = run(&mut e, 256);
                }
                let status = h.preview_status();
                let stop = end.unwrap_or(2.0);
                assert!(status.finished, "{source_rate} {end:?}: {status:?}");
                assert_eq!(status.generation, 7);
                assert_eq!(h.audition(), None);
                // The last position reached: the region end (within one read step).
                assert!(
                    status.position_seconds >= stop - 1e-9
                        && status.position_seconds < stop + 1.5 / source_rate,
                    "{source_rate} {end:?}: {status:?}"
                );
            }
        }
    }

    #[test]
    fn silent_engine_writes_every_output_sample() {
        let (mut e, mut h) = engine(64);
        let out = run(&mut e, 200);
        assert!(out.channel(0).iter().all(|s| *s == 0.0));
        assert!(out.channel(1).iter().all(|s| *s == 0.0));
        let t = h.poll().unwrap();
        assert_eq!(t.block_index, 1);
        assert_eq!(t.frames, 200);
    }

    #[test]
    fn commands_apply_at_next_block() {
        let (mut e, mut h) = engine(256);
        h.transport(TransportCommand::Play).unwrap();
        assert_eq!(h.pending_commands(), 1);
        run(&mut e, 128);
        let t = h.poll().unwrap();
        assert_eq!(t.play_state, PlayState::Playing);
        assert_eq!(t.playhead, 128);
        assert_eq!(h.shared().playhead.load(Ordering::Relaxed), 128);
        h.transport(TransportCommand::Stop).unwrap();
        run(&mut e, 128);
        assert_eq!(h.poll().unwrap().play_state, PlayState::Stopped);
    }

    #[test]
    fn tempo_map_swap_preserves_musical_position_and_returns_garbage() {
        let (mut e, mut h) = engine(512);
        h.transport(TransportCommand::LocateBeats(8.0)).unwrap();
        run(&mut e, 1);
        let before = e.transport().position();
        let beats = e.tempo_map().samples_to_beats(before);
        let map = TempoMap::constant(48_000.0, 60.0, TimeSignature::COMMON);
        let expected = map.beats_to_samples(beats);
        h.send(Command::SetTempoMap(Box::new(map))).unwrap();
        run(&mut e, 1);
        assert_eq!(e.transport().position(), expected);
        assert!((expected - 384_000).abs() <= 1);
        assert_eq!(h.collect_garbage(), 1);
        let t = h.poll().unwrap();
        assert!((t.tempo_bpm - 60.0).abs() < 1e-12);
    }

    /// With a tempo map, pattern mode reports the tempo where the pattern plays
    /// (its cursor from beat 0), not at the held song playhead; song mode reports the song's.
    #[test]
    fn pattern_mode_reports_the_tempo_at_the_pattern_cursor() {
        use crate::tempo::{TempoPoint, TempoShape};
        let (mut e, mut h) = engine(512);
        let map = TempoMap::build(
            48_000.0,
            118.0,
            TimeSignature::COMMON,
            &[
                TempoPoint {
                    beat: 0.0,
                    bpm: 118.0,
                    shape: TempoShape::Step,
                },
                TempoPoint {
                    beat: 8.0,
                    bpm: 90.0,
                    shape: TempoShape::Step,
                },
            ],
            &[],
        );
        h.send(Command::SetTempoMap(Box::new(map))).unwrap();
        // Song bar 6: beat 20, past the change to 90.
        h.transport(TransportCommand::LocateBeats(20.0)).unwrap();
        run(&mut e, 1);
        let song = h.poll().unwrap();
        assert!((song.tempo_bpm - 90.0).abs() < 1e-9, "{}", song.tempo_bpm);
        h.send(Command::SetPlayMode(crate::transport::PlayMode::Pattern))
            .unwrap();
        h.transport(TransportCommand::Play).unwrap();
        run(&mut e, 4);
        let pattern = h.poll().unwrap();
        assert!(pattern.pattern_playhead_beats < 8.0);
        assert!(
            (pattern.tempo_bpm - 118.0).abs() < 1e-9,
            "the pattern plays at 118: {}",
            pattern.tempo_bpm
        );
    }

    #[test]
    fn mismatched_tempo_map_is_rejected() {
        let (mut e, mut h) = engine(512);
        let map = TempoMap::constant(44_100.0, 60.0, TimeSignature::COMMON);
        h.send(Command::SetTempoMap(Box::new(map))).unwrap();
        run(&mut e, 16);
        assert!((e.tempo_map().base_bpm() - DEFAULT_BPM).abs() < 1e-12);
        assert_eq!(h.collect_garbage(), 1);
    }

    #[test]
    #[allow(clippy::float_cmp, reason = "exact sample values")]
    fn the_input_peak_is_kept_until_it_is_read() {
        let (mut e, h) = engine(64);
        assert_eq!(h.take_input_peak(), 0.0);
        let mut input = AudioBuffer::new(2, 32);
        input.view_mut().fill(0.1);
        input.channel_mut(1)[7] = -0.6;
        let mut out = AudioBuffer::new(2, 32);
        e.run_device_block(32, input.view(), out.view_mut(), StreamTime::default());
        // A quieter block later does not lower the held peak; the read starts it again.
        input.view_mut().fill(0.2);
        e.run_device_block(32, input.view(), out.view_mut(), StreamTime::default());
        assert_eq!(h.take_input_peak(), 0.6);
        assert_eq!(h.take_input_peak(), 0.0);
        e.run_device_block(32, input.view(), out.view_mut(), StreamTime::default());
        assert_eq!(h.take_input_peak(), 0.2);
        // Without input channels there is no level.
        run(&mut e, 32);
        assert_eq!(h.take_input_peak(), 0.0);
    }

    /// Drives the engine with its first output fed back into its input `delay` frames later at
    /// `gain` (a cable from output to input; `delay` at least one block), until the loopback
    /// measure is over. Returns the result and what the first output played.
    fn loop_back(
        e: &mut Engine,
        h: &mut EngineHandle,
        delay: usize,
        gain: f32,
        block: usize,
    ) -> (LoopbackPoll, Vec<f32>) {
        let mut played: Vec<f32> = Vec::new();
        let mut input = AudioBuffer::new(1, block);
        let mut out = AudioBuffer::new(2, block);
        for _ in 0..4 * 48_000 / block {
            let base = played.len();
            for (i, s) in input.channel_mut(0).iter_mut().enumerate() {
                let t = base + i;
                *s = if t >= delay {
                    played[t - delay] * gain
                } else {
                    0.0
                };
            }
            #[allow(clippy::cast_possible_truncation, reason = "a test block")]
            e.run_device_block(
                block as u32,
                input.view(),
                out.view_mut(),
                StreamTime::default(),
            );
            played.extend_from_slice(out.channel(0));
            h.collect_garbage();
            match h.poll_loopback() {
                LoopbackPoll::Measuring => {}
                done => return (done, played),
            }
        }
        panic!("the measure never ended");
    }

    #[test]
    fn a_loopback_measure_finds_the_round_trip() {
        for (delay, block) in [(300usize, 64usize), (1_000, 100)] {
            let (mut e, mut h) = engine(64);
            assert_eq!(h.poll_loopback(), LoopbackPoll::Idle);
            h.start_loopback().unwrap();
            assert_eq!(h.start_loopback(), Err(LoopbackError::AlreadyRunning));
            let (got, played) = loop_back(&mut e, &mut h, delay, 0.5, block);
            assert_eq!(
                got,
                LoopbackPoll::Finished(Ok(crate::loopback::LoopbackMeasure {
                    round_trip_frames: u32::try_from(delay).unwrap(),
                    found: 4,
                })),
                "delay {delay}, block {block}"
            );
            // The clicks are moderate, never full scale.
            let peak = played.iter().fold(0.0f32, |m, s| m.max(s.abs()));
            assert!(peak > 0.2 && peak <= crate::loopback::CLICK_PEAK, "{peak}");
            // Handed out once.
            assert_eq!(h.poll_loopback(), LoopbackPoll::Idle);
        }
    }

    #[test]
    fn a_loopback_measure_that_hears_nothing_or_is_stopped_gives_no_latency() {
        let finished = |e: &mut Engine, h: &mut EngineHandle, gain: f32| {
            h.start_loopback().unwrap();
            loop_back(e, h, 200, gain, 64).0
        };
        let (mut e, mut h) = engine(64);
        assert_eq!(
            finished(&mut e, &mut h, 0.0),
            LoopbackPoll::Finished(Err(LoopbackError::InputSilent))
        );
        // Cancelled before it heard anything.
        h.start_loopback().unwrap();
        h.cancel_loopback();
        assert_eq!(
            loop_back(&mut e, &mut h, 200, 0.5, 64).0,
            LoopbackPoll::Finished(Err(LoopbackError::Cancelled))
        );
        // Without an input channel.
        h.start_loopback().unwrap();
        run(&mut e, 64);
        h.collect_garbage();
        assert_eq!(
            h.poll_loopback(),
            LoopbackPoll::Finished(Err(LoopbackError::NoInput))
        );
        // The transport starting ends it; a rolling transport refuses it.
        h.start_loopback().unwrap();
        h.transport(TransportCommand::Play).unwrap();
        assert_eq!(
            loop_back(&mut e, &mut h, 200, 0.5, 64).0,
            LoopbackPoll::Finished(Err(LoopbackError::TransportRunning))
        );
        h.poll();
        assert_eq!(h.start_loopback(), Err(LoopbackError::TransportRunning));
    }

    #[test]
    #[allow(clippy::float_cmp, reason = "exact gains")]
    fn the_normal_output_fades_out_and_back_in_around_a_measure() {
        let (mut e, _h) = engine(64);
        let input = AudioBuffer::new(1, 64);
        let mut out = AudioBuffer::new(2, 64);
        // 10 ms at 48 kHz: 480 frames from full to silent.
        let step = 1.0 / 480.0;
        let mut last = 1.0f32;
        e.loopback = Some(LoopbackProbe::new(48_000.0));
        for block in 0..10 {
            out.view_mut().fill(1.0);
            e.loopback_stage(&input.view(), &mut out.view_mut(), 64, false);
            for (i, s) in out.channel(0).iter().enumerate() {
                assert!(
                    *s <= last && last - *s <= step + 1e-6,
                    "block {block} frame {i}"
                );
                last = *s;
            }
            assert_eq!(out.channel(0), out.channel(1));
        }
        assert_eq!(last, 0.0);
        // The measure leaves: the output comes back the same way.
        e.loopback = None;
        for block in 0..10 {
            out.view_mut().fill(1.0);
            e.loopback_stage(&input.view(), &mut out.view_mut(), 64, false);
            for (i, s) in out.channel(0).iter().enumerate() {
                assert!(
                    *s >= last && *s - last <= step + 1e-6,
                    "block {block} frame {i}"
                );
                last = *s;
            }
        }
        assert_eq!(last, 1.0);
        assert_eq!(e.loopback_gain, 1.0);
    }

    #[test]
    fn the_master_input_latency_is_readable_from_the_handle() {
        let (mut e, h) = engine(64);
        run(&mut e, 64);
        assert_eq!(h.master_input_latency(), 0);
    }

    /// The cost of the input level scan on a stereo 512-frame block. Run with `--release
    /// -- --ignored --nocapture`.
    #[test]
    #[ignore = "a timing measurement"]
    fn measure_the_input_peak_scan() {
        let mut input = AudioBuffer::new(2, 512);
        for ch in 0..2 {
            for (i, s) in input.channel_mut(ch).iter_mut().enumerate() {
                #[allow(clippy::cast_precision_loss, reason = "a test signal")]
                let x = (i as f32 * 0.37 + ch as f32).sin() * 0.5;
                *s = x;
            }
        }
        let runs = 200_000u32;
        let started = std::time::Instant::now();
        let mut sum = 0.0f32;
        for _ in 0..runs {
            sum += input_block_peak(&std::hint::black_box(input.view()), 512);
        }
        let elapsed = started.elapsed();
        println!(
            "input peak scan, 2 x 512 frames: {:.0} ns a block (sum {sum})",
            elapsed.as_secs_f64() * 1e9 / f64::from(runs)
        );
    }

    #[test]
    fn large_device_blocks_are_split() {
        let (mut e, mut h) = engine(64);
        h.transport(TransportCommand::Play).unwrap();
        run(&mut e, 1000);
        assert_eq!(e.transport().position(), 1000);
        assert_eq!(h.poll().unwrap().frames, 1000);
    }

    #[test]
    fn mono_and_multichannel_outputs() {
        let (mut e, _h) = engine(64);
        let mut mono = AudioBuffer::new(1, 32);
        mono.view_mut().fill(3.0);
        e.run_device_block(
            32,
            AudioView::empty(),
            mono.view_mut(),
            StreamTime::default(),
        );
        assert!(mono.channel(0).iter().all(|s| *s == 0.0));
        let mut eight = AudioBuffer::new(8, 32);
        eight.view_mut().fill(3.0);
        e.run_device_block(
            32,
            AudioView::empty(),
            eight.view_mut(),
            StreamTime::default(),
        );
        for ch in 0..8 {
            assert!(eight.channel(ch).iter().all(|s| *s == 0.0));
        }
    }

    #[test]
    fn xruns_are_counted() {
        let (mut e, mut h) = engine(64);
        let mut out = AudioBuffer::new(2, 16);
        e.run_device_block(
            16,
            AudioView::empty(),
            out.view_mut(),
            StreamTime {
                discontinuity: true,
                ..StreamTime::default()
            },
        );
        assert_eq!(h.poll().unwrap().xruns, 1);
    }

    #[test]
    fn full_command_queue_reports_error() {
        let (_e, mut h) = Engine::new(EngineConfig {
            command_capacity: 2,
            ..EngineConfig::default()
        });
        h.transport(TransportCommand::Play).unwrap();
        h.transport(TransportCommand::Stop).unwrap();
        assert!(matches!(
            h.transport(TransportCommand::Play),
            Err(SendError::Full(_))
        ));
    }

    #[test]
    fn transport_commands_pass_a_full_return_queue_in_order() {
        let (mut e, mut h) = engine(64);
        // The control side has not collected for a long time: the return queue is full.
        while e
            .garbage
            .push(Garbage::Rejected(Command::StopAudition))
            .is_ok()
        {}
        // Queued without the collect `send` does first.
        assert!(
            h.commands
                .push(Command::Transport(TransportCommand::Play))
                .is_ok()
        );
        run(&mut e, 64);
        assert_eq!(e.transport().play_state(), PlayState::Playing);
        // A command that may return something waits at the head, and what follows waits
        // behind it.
        assert!(h.commands.push(Command::StopAudition).is_ok());
        assert!(
            h.commands
                .push(Command::Transport(TransportCommand::Stop))
                .is_ok()
        );
        run(&mut e, 64);
        assert_eq!(e.transport().play_state(), PlayState::Playing);
        assert!(h.collect_garbage() > 0);
        run(&mut e, 64);
        assert_eq!(e.transport().play_state(), PlayState::Stopped);
        assert_eq!(h.pending_commands(), 0);
    }

    /// A UI that did not poll while stopped finds the queue full of stale Stopped
    /// frames; the block after its Play must still read as playing, with the playhead moving.
    #[test]
    fn poll_reports_the_newest_block_when_the_telemetry_queue_was_full() {
        let (mut e, mut h) = Engine::new(EngineConfig {
            max_block_frames: 64,
            telemetry_capacity: 4,
            ..EngineConfig::default()
        });
        for _ in 0..10 {
            run(&mut e, 64);
        }
        assert!(h.shared().dropped_telemetry.load(Ordering::Relaxed) > 0);
        h.transport(TransportCommand::Play).unwrap();
        run(&mut e, 64);
        let frame = h.poll().unwrap();
        assert_eq!(frame.block_index, 11);
        assert_eq!(frame.play_state, PlayState::Playing);
        assert_eq!(frame.playhead, 64);
        assert_eq!(frame.frames, 64);
        assert!(frame.playhead_beats > 0.0);
        assert!(!frame.play_pending);
        // Exactly as the queued frame would have read.
        run(&mut e, 64);
        let queued = h.poll().unwrap();
        assert_eq!(queued.block_index, 12);
        assert_eq!(queued.playhead, 128);
        // No new block: the same frame, nothing older taken back.
        assert_eq!(h.poll().unwrap(), queued);
    }

    /// Between the audio thread taking a Play off the queue and publishing its block,
    /// the telemetry still says Stopped; the command must still count as on its way.
    #[test]
    fn a_taken_command_stays_pending_until_its_block_is_published() {
        let (mut e, mut h) = engine(64);
        run(&mut e, 64);
        assert_eq!(h.pending_commands(), 0);
        h.transport(TransportCommand::Play).unwrap();
        assert_eq!(h.pending_commands(), 1);
        e.drain_commands();
        assert_eq!(e.transport().play_state(), PlayState::Playing);
        assert_eq!(h.poll().unwrap().play_state, PlayState::Stopped);
        assert_eq!(h.pending_commands(), 1);
        run(&mut e, 64);
        assert_eq!(h.poll().unwrap().play_state, PlayState::Playing);
        assert_eq!(h.pending_commands(), 0);
    }

    #[test]
    fn a_synthesised_frame_matches_the_queued_one() {
        let (mut e, mut h) = engine(64);
        h.transport(TransportCommand::Play).unwrap();
        run(&mut e, 48);
        let blocks = h.shared().blocks.load(Ordering::Acquire);
        let from_atomics = h.shared().telemetry(blocks);
        let queued = h.poll().unwrap();
        assert_eq!(from_atomics, queued);
    }

    #[test]
    fn a_project_that_is_off_still_publishes_its_transport() {
        let (mut e, mut h) = engine(64);
        h.transport(TransportCommand::Play).unwrap();
        h.send(Command::SetProjectActive(false)).unwrap();
        run(&mut e, 64);
        let frame = h.poll().unwrap();
        assert_eq!(frame.block_index, 1);
        assert_eq!(frame.play_state, PlayState::Playing);
        assert!(!frame.play_pending);
        h.transport(TransportCommand::Stop).unwrap();
        run(&mut e, 64);
        let frame = h.poll().unwrap();
        assert_eq!(frame.block_index, 2);
        assert_eq!(frame.play_state, PlayState::Stopped);
        assert!(frame.master_peak.iter().all(|p| *p == 0.0));
    }
}
