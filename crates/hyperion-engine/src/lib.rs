//! Engine: transport and tempo/time-signature map, timeline playback of audio
//! clips and MIDI clips/patterns, sample-accurate automation, latency-compensated recording,
//! metronome, offline render/bounce/freeze and the lock-free engine <-> UI command/telemetry
//! protocol.
//!
//! The engine is driven entirely by typed commands; it never reads UI state directly.
//!
//! * [`engine`] — [`Engine`], the real-time [`AudioCallback`] implementation,
//!   and [`EngineHandle`], its control-side counterpart.
//! * [`protocol`] — commands (UI -> engine), telemetry (engine -> UI), returned garbage.
//! * [`tempo`] — immutable compiled tempo/meter map: sample <-> beat conversion.
//! * [`transport`] — play/stop, loop, punch, pre-roll, count-in and per-block segmentation.
//! * [`track_pitch`] — track pitch bend and vibrato lanes (reserved slot -2) on a track's signal.
//! * [`metronome`] — click generator (legacy sound and timing).
//! * [`mixer`] — pan/gain laws, fader taper, gain smoothing, meters.
//! * [`automation`] — breakpoint lanes and curve shapes.
//! * [`automation_modes`] — Read / Touch / Latch / Write passes over a lane.
//! * [`automation_write`] — held controls in, written lane steps out (audio thread ↔ project).
//! * [`fade`] — clip fade shapes.
//! * [`clip`] — audio clip playback.
//! * [`midi_clip`] — MIDI clip scheduling.
//! * [`pattern`] — pattern/step-sequencer engine: snapshots, scheduling, sampler and synth voices,
//!   pattern mixer, plug-in lane MIDI.
//! * [`session`] — engine-side session description (tracks, routes, inserts, clips).
//! * [`plan`] — session compiler and the compiled mixer graph the audio thread runs.
//! * [`stage`] — Clip Stage session player: slots launched in time with the transport.
//! * [`looper`] — live loopers: record-to-loop on a track, overdub layers, undo and redo.
//! * [`render`] — offline render (bounce): faster than real time, cancellable, with progress.
//! * [`driver`] — interim manual and real-time null device drivers.
//!
//! Real-time rules: everything reachable from
//! [`Engine::run_device_block`](engine::Engine::run_device_block) is allocation-, lock- and panic-free.
//!
//! [`AudioCallback`]: hyperion_audio_io::AudioCallback

pub mod audition;
pub mod automation;
pub mod automation_modes;
pub mod automation_write;
pub mod clip;
pub mod clip_stretch;
pub mod console;
pub mod control_room;
pub mod driver;
pub mod engine;
pub mod external_instrument;
pub mod fade;
pub mod hits;
pub mod input;
pub mod input_route;
pub mod live_delay;
mod loop_bridge;
pub mod loopback;
pub mod looper;
pub mod loudness;
pub mod master_stage;
pub mod metronome;
pub mod midi_clip;
pub mod mixer;
pub mod modulation;
pub mod one_shot;
pub mod output_capture;
pub mod pattern;
pub mod plan;
pub mod protocol;
pub mod record;
pub mod reference;
pub mod remote_map;
pub mod render;
pub mod session;
pub mod stage;
pub mod sync_clock;
pub mod tempo;
pub mod track_pitch;
pub mod transport;
pub mod volume_gate;
pub mod workers;

pub use audition::{
    AUDITION_FADE_FRAMES, AUDITION_UNDERRUN_FADE_FRAMES, AuditionParams, AuditionShaping,
    AuditionSource, AuditionStreamWriter, AuditionVoice, PreviewRegion, PreviewStatus,
};
pub use engine::{
    AUDITION_PORT, Engine, EngineConfig, EngineHandle, IDLE_AFTER_SECONDS, LIVE_MIDI_CAPACITY,
    LiveLaneNote, LiveMidiEvent, LiveMidiSender,
};
pub use looper::{LooperRequest, LooperSetup, LooperState, LooperView};
pub use plan::{RenderTarget, SessionCompiler, SessionPlan, TempoFollow};
pub use session::SessionDesc;
pub use stage::{StageRequest, StageRt, StageView};
pub use tempo::TempoMap;
pub use transport::Transport;
