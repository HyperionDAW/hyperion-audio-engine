//! Engine <-> control protocol.
//!
//! * [`Command`]: control/UI thread -> audio thread, through a wait-free SPSC queue, applied at the
//!   start of the next block ("an edit takes effect at the next block start", legacy semantics).
//!   Large objects (tempo maps, session plans) are built off the audio thread and handed over as
//!   `Box`es: moving a box through the queue does not allocate.
//! * [`Garbage`]: audio thread -> control thread. Everything the engine replaces is sent back so it
//!   is dropped (deallocated) off the audio thread.
//! * [`Telemetry`]: audio thread -> UI, one `Copy` frame per processed block. Per-track meters are
//!   published through shared atomics instead ([`crate::plan::MeterBank`]).

use crate::audition::{AuditionShaping, AuditionVoice};
use crate::reference::ReferenceVoice;
use std::sync::Arc;

use crate::input::{InputMixerRt, InputStripChange};
use crate::loopback::LoopbackProbe;
use crate::looper::{LoopLayer, LooperRequest, LooperRt};
use crate::pattern::PatternSetSnapshot;
use crate::plan::{CueMixChange, SessionPlan, TrackChange};
use crate::record::RecorderRt;
use crate::record::capture::CaptureSession;
use crate::record::retro::RetroAudioRing;
use crate::session::TrackId;
use crate::stage::{StageRequest, StageRt};
use crate::sync_clock::SyncClockOut;
use crate::tempo::TempoMap;
use crate::transport::{PlayState, TransportCommand};
use hyperion_core::EventBody;
use hyperion_dsp::translation_check::TranslationCheck;

/// Command from the control side to the engine.
#[derive(Debug)]
#[non_exhaustive]
pub enum Command {
    /// Transport control.
    Transport(TransportCommand),
    /// Replace the tempo/meter map. The playhead keeps its musical position. The map must use
    /// the engine sample rate (it is re-targeted otherwise, which allocates on the control side
    /// only: the engine never converts maps itself and rejects mismatching ones).
    ///
    /// Clips and MIDI notes of the running session stay at the sample positions they were
    /// compiled for; after a tempo edit send [`Command::SetSession`] with a plan compiled against
    /// the new map instead (it replaces the map too).
    SetTempoMap(Box<TempoMap>),
    /// Replace the session (tracks, routes, clips, inserts) and the tempo map it was compiled
    /// with. Track and insert state carries over by id. Rejected when the plan does not match the
    /// engine configuration.
    SetSession(Box<SessionPlan>),
    /// Live change of one track's parameters (fader, pan, mute, solo, mono, insert bypass).
    SetTrack {
        /// The track.
        track: TrackId,
        /// The change.
        change: TrackChange,
    },
    /// A user move of a modulated insert parameter: the plug-in's editor, the
    /// generic editor, or a program change the host reported. The parameter's base becomes
    /// `value` from the next segment, whatever the engine sent last; the modulation goes on on
    /// top of it. On a track in Touch, Latch or Write a touched parameter that no lane takes
    /// binds one of the track's spare lanes and records its first pass from `value`
    /// ([`LaneWriteOp::Unwritten`](crate::automation_write::LaneWriteOp::Unwritten) when none
    /// is free). Ignored otherwise.
    SetParameterBase {
        /// The track.
        track: TrackId,
        /// Insert slot index.
        slot: i32,
        /// Parameter index
        /// ([`TargetKind::Parameter`](crate::modulation::TargetKind::Parameter)).
        parameter: i32,
        /// The new base, normalized `0..=1`.
        value: f32,
    },
    /// Master output gain (linear, legacy default 1.0).
    SetMasterGain(f32),
    /// A preview note on lane `lane` (index) of pattern `pattern` (legacy pattern-editor
    /// audition, `body` a note-on or note-off): it plays the lane's own sampler or synth voice
    /// or goes to the lane's plug-in, held until its note-off, whether the transport runs or
    /// not. The track that plays the active pattern in Pattern mode takes it, else the first
    /// track with a pattern player; dropped when there is none.
    PatternLaneNote {
        /// Pattern index.
        pattern: u8,
        /// Lane index in the pattern.
        lane: u32,
        /// The note-on or note-off (other events are dropped).
        body: EventBody,
    },
    /// Master output mute (session state like legacy, not saved; off by default). The master
    /// output and the meters behind it go silent, ramped over one block.
    SetMasterMute(bool),
    /// Master output balance `-1..=1` (session state like legacy, not saved; centre by
    /// default), the track pan law behind the master gain, ramped over one block. NaN counts
    /// as centre.
    SetMasterPan(f32),
    /// Song or Pattern mode ([`PlayMode`](crate::transport::PlayMode); not saved, Song by
    /// default). In Pattern mode the arrangement's clips stop sounding, the song playhead holds
    /// while rolling and the active pattern plays from its own cursor
    /// ([`Self::SetActivePattern`]); everything else (inserts, live input) keeps running.
    /// Later sessions keep the mode.
    SetPlayMode(crate::transport::PlayMode),
    /// The user drags the playhead (a ruler press until its
    /// release): MIDI clips start no notes while it is set (their releases still go out), so
    /// the locates of a drag do not strike every note they cross. Clearing it chases the
    /// notes sounding at the playhead, as a locate does. Later sessions keep it.
    SetScrubbing(bool),
    /// The pattern Pattern mode plays (`0..64`; 0 by default, not
    /// saved here). It plays from its own cursor into the session's
    /// [`pattern_target`](crate::session::SessionDesc::pattern_target), while the song playhead
    /// holds. A switch while playing takes effect at once and keeps the cursor (wrapped by the
    /// new length). Out-of-range indices are ignored.
    SetActivePattern(u8),
    /// The Pattern-mode selection loop (`None`: the whole pattern).
    SetPatternLoop(Option<crate::pattern::PatternLoop>),
    /// Moves the Pattern-mode cursor to this many beats from the pattern start (a rewind sends 0).
    /// Stop already puts it back at 0; a song
    /// [`Locate`](crate::transport::TransportCommand::Locate) does not move it.
    LocatePattern(f64),
    /// Project power (on by default). Off: the output is silent, the
    /// session is not processed (plug-ins are not suspended), live MIDI is dropped and nothing
    /// is monitored or recorded; the first block off fades out, the first block on fades in.
    /// The control side stops the transport itself.
    SetProjectActive(bool),
    /// Metronome on/off and level (linear).
    SetMetronome {
        /// Clicks while rolling.
        enabled: bool,
        /// Click gain.
        gain: f32,
    },
    /// Whether the metronome accents bar starts (on by default). Off in free time (a project
    /// without a meter): every click, count-in included, is the plain beat click. Plain flag,
    /// real-time safe.
    SetMetronomeAccent(bool),
    /// Attach (or with `None` detach) the audio-thread half of a recorder (see
    /// [`crate::record`]). The previous one is returned as [`Garbage::Recorder`].
    SetRecorder(Option<Box<RecorderRt>>),
    /// Starts a preview voice on top of the mix, replacing the current one (which fades out).
    /// See [`crate::audition`]; usually sent with
    /// [`EngineHandle::start_audition`](crate::EngineHandle::start_audition).
    StartAudition(Box<AuditionVoice>),
    /// Fades the preview voice out (no effect when none sounds).
    StopAudition,
    /// Fades the preview voice out when it was started with this generation (a view that no
    /// longer owns the preview cannot stop a newer one).
    StopAuditionOf(u64),
    /// Replaces the shaping of the preview voice started with `generation`; the playhead
    /// stays. Other voices are left alone.
    ShapeAudition {
        /// Generation of the voice to change.
        generation: u64,
        /// The new settings.
        shaping: AuditionShaping,
    },
    /// Loads (or with `None` removes) the reference of the A/B ([`crate::reference`]). The previous
    /// one, or a refused one (offline engine, other rate), is returned as [`Garbage::Reference`].
    /// Usually sent with
    /// [`EngineHandle::set_reference`](crate::EngineHandle::set_reference).
    SetReference(Option<Box<ReferenceVoice>>),
    /// Attach (or with `None` detach) the input mixer (see [`crate::input`]). The previous one
    /// is returned as [`Garbage::InputMixer`].
    SetInputMixer(Option<Box<InputMixerRt>>),
    /// Switches the retrospective audio record on (or off with `None`): the engine writes the
    /// first two device inputs into the ring every block. The previous ring is returned as
    /// [`Garbage::RetroAudio`]. Usually sent with
    /// [`EngineHandle::set_retro_audio`](crate::EngineHandle::set_retro_audio).
    SetRetroAudio(Option<Arc<RetroAudioRing>>),
    /// Switches the live voice input on (or off with `None`): the engine writes the ring's
    /// picked device inputs into it every block. The previous ring is returned as
    /// [`Garbage::RetroAudio`]. Sent by
    /// [`EngineHandle::set_voice_input`](crate::EngineHandle::set_voice_input).
    SetVoiceInput(Option<Arc<RetroAudioRing>>),
    /// Switches the history of the final stereo output on (or off with `None`), for the
    /// spectrum analyser; the previous ring is returned as [`Garbage::RetroAudio`]. Usually
    /// sent with [`EngineHandle::set_output_history`](crate::EngineHandle::set_output_history).
    SetOutputHistory(Option<Arc<RetroAudioRing>>),
    /// Attaches a shared input capture session ([`crate::record::capture`]) to the engine's
    /// capture tap. While another one is attached it comes back as [`Garbage::Rejected`].
    AttachCapture(Arc<CaptureSession>),
    /// Detaches the capture session; it comes back as [`Garbage::Capture`].
    DetachCapture,
    /// Replaces (or with `None` removes) the MIDI clock out generator
    /// ([`crate::sync_clock`]); the previous one is returned as [`Garbage::SyncClock`].
    SetSyncClock(Option<Box<SyncClockOut>>),
    /// Installs the Translation Check monitor (prepared off the audio thread), which then
    /// processes the main output pair of every real-time block. Sent by
    /// [`EngineHandle::translation_check`](crate::EngineHandle::translation_check); the
    /// previous one is returned as [`Garbage::TranslationCheck`].
    SetTranslationCheck(Box<TranslationCheck>),
    /// Live change of one cue mix of the running session (on, mute, gain, outputs).
    SetCueMix {
        /// The mix, `0..4`.
        mix: u8,
        /// The change.
        change: CueMixChange,
    },
    /// Live change of one input strip (gain, balance, mute, polarity, dry recording).
    SetInputStrip {
        /// The strip's id.
        strip: u32,
        /// The change.
        change: InputStripChange,
    },
    /// Replaces the pattern set of the running session without a new plan: the edit path of
    /// the pattern editor (a step, a note, a lane setting). The pattern players keep their
    /// voices and positions. The session must have been compiled with a pattern set of the
    /// same shape (the same pattern clips, plug-in lanes and mixer chains).
    SetPatternSet(Arc<PatternSetSnapshot>),
    /// Replaces the Clip Stage session player ([`crate::stage`]); the new one takes over what
    /// the old one plays.
    SetStage(Box<StageRt>),
    /// A request to the Clip Stage session player (dropped without one).
    Stage(StageRequest),
    /// A live looper takes over a new loop ([`crate::looper`]); the loop it ran is dropped.
    /// Sent by [`EngineHandle::looper_arm`](crate::EngineHandle::looper_arm).
    LooperArm {
        /// The looper.
        looper: u8,
        /// The loop, built on the control thread.
        rt: Box<LooperRt>,
    },
    /// A spare layer for a looper's loop: the layer of its next overdub.
    LooperLayer {
        /// The looper.
        looper: u8,
        /// The loop it is for (handed back when that loop is gone).
        generation: u64,
        /// The layer.
        layer: Arc<LoopLayer>,
    },
    /// A request to a looper's loop, handled at the start of the next block.
    Looper {
        /// The looper.
        looper: u8,
        /// The loop it is for (dropped when that loop is gone).
        generation: u64,
        /// The request.
        request: LooperRequest,
    },
    /// Starts a loopback latency measure with this probe ([`crate::loopback`]); it always
    /// comes back as [`Garbage::Loopback`], refused or measured. Sent by
    /// [`EngineHandle::start_loopback`](crate::EngineHandle::start_loopback).
    StartLoopback(Box<LoopbackProbe>),
    /// Ends the running loopback measure early (its probe comes back as cancelled).
    StopLoopback,
    /// Moves a macro knob of the modulation ([`crate::modulation`]) to `value` (0..=1) without
    /// a new plan. An id that is not a macro source is ignored.
    SetMacro {
        /// The macro source's id.
        source_id: u32,
        /// The knob position, clamped to 0..=1.
        value: f32,
    },
    /// Publishes the value of the external modulation sources with `key` (an Energy Follower
    /// plug-in's output). A non-finite value reads as 0.
    PublishModulation {
        /// The external sources' key.
        key: u64,
        /// The value.
        value: f32,
    },
}

/// Objects returned by the engine for deallocation off the audio thread.
#[derive(Debug)]
#[non_exhaustive]
pub enum Garbage {
    /// A replaced tempo map.
    TempoMap(Box<TempoMap>),
    /// A replaced session plan (with the processors that left the session).
    Session(Box<SessionPlan>),
    /// A detached recorder (its chunk buffers are freed here).
    Recorder(Box<RecorderRt>),
    /// A preview voice that was replaced or has played out (its audio is released here).
    Audition(Box<AuditionVoice>),
    /// A reference of the A/B that was replaced, removed or refused (its audio is released
    /// here).
    Reference(Box<ReferenceVoice>),
    /// A detached input mixer.
    InputMixer(Box<InputMixerRt>),
    /// A replaced retrospective audio record or output history (its audio is freed here).
    RetroAudio(Arc<RetroAudioRing>),
    /// A detached capture session.
    Capture(Arc<CaptureSession>),
    /// A replaced MIDI clock out generator.
    SyncClock(Box<SyncClockOut>),
    /// A replaced Translation Check monitor.
    TranslationCheck(Box<TranslationCheck>),
    /// A replaced pattern set.
    PatternSet(Arc<PatternSetSnapshot>),
    /// A replaced Clip Stage player.
    Stage(Box<StageRt>),
    /// A looper's loop that was replaced or cleared.
    Looper(Box<LooperRt>),
    /// A layer of a looper's loop: a finished one (the handle keeps a reference to read the
    /// loop) or one the loop dropped.
    LoopLayer {
        /// The looper.
        looper: u8,
        /// The layer is finished and part of the loop.
        finished: bool,
        /// The layer.
        layer: Arc<LoopLayer>,
    },
    /// A finished, refused or ended loopback measure. The handle keeps it for
    /// [`EngineHandle::poll_loopback`](crate::EngineHandle::poll_loopback).
    Loopback(Box<LoopbackProbe>),
    /// A command the engine could not apply (for example a tempo map with the wrong sample rate).
    Rejected(Command),
}

/// One telemetry frame, published after every processed device block.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Telemetry {
    /// Number of device blocks processed so far (this one included).
    pub block_index: u64,
    /// Device frame counter at the start of the block.
    pub device_position: u64,
    /// Host clock (ns) of the block start as reported by the backend.
    pub host_time_ns: u64,
    /// Frames in the block.
    pub frames: u32,
    /// Transport state after the block.
    pub play_state: PlayState,
    /// A Play is waiting for the streamed clips under the playhead (up to
    /// `PLAY_SOURCE_WAIT_SECONDS`): `play_state` still says [`PlayState::Stopped`], but the
    /// transport starts on its own when the wait ends. A Stop or a second toggle cancels it,
    /// a Play does not; a toggle key must therefore treat this as rolling. A count-in is not
    /// a wait: it shows as [`PlayState::CountIn`].
    pub play_pending: bool,
    /// Playhead after the block (timeline sample of the next frame).
    pub playhead: i64,
    /// Playhead in quarter-note beats.
    pub playhead_beats: f64,
    /// Pattern-mode cursor after the block, in samples from the active pattern's start
    /// ([`Command::SetActivePattern`]). It moves only while rolling in Pattern mode (the song
    /// `playhead` holds then) and is 0 after a Stop.
    pub pattern_playhead: i64,
    /// [`Self::pattern_playhead`] in beats from the pattern start.
    pub pattern_playhead_beats: f64,
    /// Tempo at the playhead.
    pub tempo_bpm: f64,
    /// Recording captured at least one frame of this block.
    pub recording: bool,
    /// Remaining count-in samples (0 when not counting in).
    pub count_in_remaining: i64,
    /// Master output block peak per channel (L, R), after master gain.
    pub master_peak: [f32; 2],
    /// Processing time of this block divided by its real-time duration.
    pub load: f32,
    /// Total device discontinuities (xruns) reported by the backend so far.
    pub xruns: u64,
    /// Blocks whose processing took longer than their real-time duration.
    pub overruns: u64,
    /// Generation ([`SessionPlan::generation`](crate::SessionPlan::generation)) of the plan
    /// this block ran: the plan the control side sent last has taken over once it shows here.
    pub session_generation: u64,
    /// A session sent by the control side runs. `false` while the engine still plays the
    /// silent plan it starts with (no [`Command::SetSession`] applied yet): the tempo, meter
    /// and playhead are then the engine's defaults
    /// ([`DEFAULT_BPM`](crate::engine::DEFAULT_BPM), 4/4), not a project's.
    pub session_loaded: bool,
}

/// Why a command could not be queued.
#[derive(Debug)]
pub enum SendError {
    /// The command queue is full; the command is returned.
    Full(Command),
}

impl core::fmt::Display for SendError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Full(_) => f.write_str("engine command queue is full"),
        }
    }
}

impl std::error::Error for SendError {}
