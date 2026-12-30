//! Compiled sessions: the immutable-shape mixer graph the audio thread runs.
//!
//! The control side describes the session ([`SessionDesc`]) and compiles it with a
//! [`SessionCompiler`] into a [`SessionPlan`]: tracks in processing order, routes resolved to
//! indices, clips converted to sample positions with the tempo map, MIDI clips scheduled,
//! processors instantiated and prepared, and every buffer the audio thread needs allocated. The
//! plan travels to the engine in [`Command::SetSession`](crate::protocol::Command::SetSession);
//! the engine swaps it in at a block boundary and returns the previous plan as garbage.
//!
//! Continuity across updates is keyed by identity: a track whose [`TrackId`] exists in the
//! running plan keeps its fader position, meter and MIDI note state; an insert whose
//! [`InsertId`] the compiler already sent is not instantiated again — the engine moves the
//! running processor (with its state) into the new plan. Removed inserts leave with the old plan
//! and are released off the audio thread.
//!
//! The mixer runs on `hyperion-graph`: every track is one graph node, every route a connection
//! (see [`graph`]). The graph orders the tracks (sources before the buses they feed, master
//! last), compensates the latency of inserts between tracks (plug-in delay compensation: every
//! path to the output is delayed to the longest one, [`SessionPlan::latency_frames`]) and can
//! run independent tracks on several threads ([`SessionCompiler::set_worker_pool`]); the result
//! is the same for any thread count.
//!
//! Compensation shifts what a track reads from the timeline: a track whose inputs arrive `d`
//! frames late plays its clips, MIDI and automation `d` frames late too, so everything meets
//! aligned at the output, `latency_frames` after the transport position. Offline render drops
//! that lead-in; a live host adds it to its output latency. Limits: the shift is applied to
//! the segment position, so around a locate or loop wrap a compensated track is off for the
//! length of its shift; bypassing an insert live does
//! not change the compensation until the next compile; a sidechain feeding a later insert of a
//! track is not delayed by the inserts before it.
//!
//! Per track and segment (see [`process`]):
//!
//! ```text
//! inputs (routes, summed by graph) ┐
//! audio clips (rolling) ──────────┼─▶ inserts (MIDI → first insert) ─▶ containment ─▶ mute/solo
//!                                 │     ─▶ pre-fader tap ─▶ mono switch ─▶ fader/pan (automation)
//! sidechain routes ─▶ aux input ──┘     ─▶ meter ─▶ (post-fader taps, master output)
//! ```

mod aux_tap;
pub(crate) mod cell;
mod cross;
mod cue;
mod graph;
mod held_notes;
mod host_levels;
mod lane_write;
mod midi_filter;
#[cfg(test)]
mod midi_route_tests;
mod modulate;
pub(crate) mod parked;
mod pattern_fx;
mod pattern_meter;
mod process;
mod remote;
mod sample_tap;
mod slot_auto;
#[cfg(test)]
mod tests;
pub(crate) mod tuning;

use core::cmp::Reverse;
use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hyperion_core::{
    AudioBuffer, AudioView, AudioViewMut, Event, EventBody, EventBuffer, ParamId, PrepareInfo,
    ProcessMode, ProcessStatus, Processor, ProcessorError, Tail, TransportInfo,
};
use hyperion_graph::{Executor, GraphIo, NodeStore};
pub use hyperion_graph::{ParallelConfig, WorkerPool};
use hyperion_rt::AtomicF32;

use self::aux_tap::{AuxOut, MAX_AUX_OUTPUTS, TapCell, TapDelay, TapOut, tap_cell};
use self::cell::ExclusiveCell;
use self::cross::{CrossPlan, KeyInput, PartProcessor, PatternPart};
pub use self::cue::{CUE_MIXES, CueMixChange};
use self::cue::{CueBus, CueSendRt, MAX_ALIGN_FRAMES};
pub(crate) use self::graph::PatternPosition;
use self::graph::{
    BuiltGraph, GraphState, PlanGraph, PlanShared, ResolvedRoute, SendLane, TapPoint,
    TrackProcessor,
};
pub use self::host_levels::{
    HostLevels, InstrumentHost, MAX_PITCH, MAX_TRIM_DB, MAX_VOLUME_DB, MIN_VOLUME_DB,
    lane_from_pitch, lane_from_volume, pitch_from_lane, volume_from_lane,
};
use self::host_levels::{HostLevelsRt, InstrumentHostRt};
use self::parked::ParkedInserts;
use self::pattern_fx::{PatternChainHost, PatternConsoleHost};
use self::pattern_meter::PatternMeters;
use self::sample_tap::SampleTap;
pub use self::sample_tap::{MAX_TAP_READ, SpectrumReader, TAP_CAPACITY};
use self::slot_auto::SlotAutomation;

use crate::automation::{AutomationLane, LaneCursor};
use crate::automation_modes::{AutomationMode, LaneWriter, parameter_key};
use crate::clip::{
    ClipEnvelopesRt, ClipModState, ClipModulationRt, ClipPitchWarp, ClipPlayback, ClipReader,
    ClipRenderer, source_window_warped,
};
use crate::console::{ConsoleParam, ConsoleRt};
use crate::engine::EngineConfig;
use crate::master_stage::MasterStageRt;
use crate::midi_clip::{self, CompiledMidiClips, MidiClipDesc, MidiClipPlayer};
use crate::mixer::dry_mix::{DelayLine, DryMix, FULLY_WET, sanitize_mix};
use crate::mixer::meter::{RmsMeter, StereoPeakMeter, VU_SECONDS};
use crate::mixer::short_term::ShortTermLoudness;
use crate::mixer::smooth::{
    DEFAULT_SMOOTHING_SECONDS, LinearSmoother, StereoFader, smoothing_frames,
};
use crate::modulation::{ModulationMonitor, ModulationPlan};
use crate::pattern::{LaneHost, PatternClipRef, PatternPlayer, PatternSetSnapshot};
use crate::session::{
    ChainLevels, ClipSource, IdleSkip, InsertId, InsertInstance, InsertSource,
    MIDI_CLIP_CHAIN_TAIL_SECONDS, MidiFxInstance, RouteKind, SendPoint, SessionDesc, TrackId,
    TrackKind,
};
use crate::tempo::TempoMap;
use crate::track_pitch::{TrackPitchLanes, TrackPitchRt};
use crate::transport::Segment;
use crate::volume_gate::VolumeGateRt;
use hyperion_midi::midifx::MidiFxProcessor;
use hyperion_midi::mpe::{ChainMpeState, NoteTuner, SlotMpeTranslator};

/// Legacy clamp of generic route gains.
pub const MAX_ROUTE_GAIN: f32 = 16.0;

/// Containment limit: samples leaving a track's insert chain are clamped to `±CONTAINMENT_LIMIT`
/// (and non-finite samples become 0) so one misbehaving plug-in cannot blow up the mix.
pub const CONTAINMENT_LIMIT: f32 = 32.0;

/// Capacity of each track's per-segment MIDI event buffer.
pub const TRACK_EVENT_CAPACITY: usize = 2048;

/// Spacing of automated parameter events, in samples of absolute timeline position (legacy
/// 32-sample controller decimation, aligned to the timeline so it does not depend on blocks).
pub const PARAM_EVENT_GRID: i64 = 32;

/// Settings a plan is compiled for. Must match the engine it is sent to.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanConfig {
    /// Sample rate in Hz.
    pub sample_rate: f64,
    /// Largest segment the plan processes (the engine's `max_block_frames`).
    pub max_block_frames: u32,
    /// Live or offline processing (given to processors in `prepare`).
    pub mode: ProcessMode,
}

impl PlanConfig {
    /// The configuration matching `config`.
    pub fn for_engine(config: &EngineConfig) -> Self {
        Self {
            sample_rate: config.sample_rate,
            max_block_frames: config.max_block_frames.max(1),
            mode: config.mode,
        }
    }

    fn max_frames(&self) -> usize {
        self.max_block_frames.max(1) as usize
    }
}

/// Why a session could not be compiled.
#[derive(Debug)]
#[non_exhaustive]
pub enum CompileError {
    /// The session has no [`TrackKind::Master`] track.
    NoMaster,
    /// More than one master track.
    MultipleMasters,
    /// Two tracks share an id.
    DuplicateTrack(TrackId),
    /// Two inserts share an id.
    DuplicateInsert(InsertId),
    /// A route names a track that does not exist.
    UnknownTrack(TrackId),
    /// A route connects a track to itself.
    SelfRoute(TrackId),
    /// The master track cannot feed other tracks.
    RouteFromMaster(TrackId),
    /// The routes form a cycle through these tracks.
    Cycle(Vec<TrackId>),
    /// The tempo map was built for another sample rate.
    SampleRateMismatch {
        /// Plan sample rate.
        plan: f64,
        /// Tempo map sample rate.
        tempo_map: f64,
    },
    /// A new insert's processor refused the configuration. No longer returned by
    /// [`SessionCompiler::compile`], which skips such an insert
    /// ([`SessionPlan::skipped_inserts`]); kept for callers that match on it.
    Prepare {
        /// The insert.
        insert: InsertId,
        /// The processor's error.
        error: ProcessorError,
    },
    /// The processing graph could not be built (message from `hyperion-graph`).
    Graph(String),
    /// A lent insert instance is not in its handle (taken, or still in another plan), or the
    /// engine-made processor of a reactivated track has not come back from the plan it ran in
    /// yet ([`TrackDesc::deactivated`](crate::session::TrackDesc::deactivated)): collect the
    /// engine's garbage and compile again.
    InstanceMissing(InsertId),
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoMaster => f.write_str("the session has no master track"),
            Self::MultipleMasters => f.write_str("the session has more than one master track"),
            Self::DuplicateTrack(id) => write!(f, "duplicate track id {}", id.0),
            Self::DuplicateInsert(id) => write!(f, "duplicate insert id {}", id.0),
            Self::UnknownTrack(id) => write!(f, "route references unknown track {}", id.0),
            Self::SelfRoute(id) => write!(f, "track {} routes to itself", id.0),
            Self::RouteFromMaster(id) => write!(f, "master track {} cannot feed a route", id.0),
            Self::Cycle(ids) => {
                f.write_str("routing cycle through tracks")?;
                for id in ids {
                    write!(f, " {}", id.0)?;
                }
                Ok(())
            }
            Self::SampleRateMismatch { plan, tempo_map } => write!(
                f,
                "tempo map sample rate {tempo_map} Hz does not match the plan ({plan} Hz)"
            ),
            Self::Prepare { insert, error } => {
                write!(f, "insert {} failed to prepare: {error}", insert.0)
            }
            Self::Graph(message) => write!(f, "processing graph: {message}"),
            Self::InstanceMissing(id) => {
                write!(f, "the instance lent to insert {} is not available", id.0)
            }
        }
    }
}

impl std::error::Error for CompileError {}

/// A live change of one track's mixer parameters ([`Command::SetTrack`]).
///
/// [`Command::SetTrack`]: crate::protocol::Command::SetTrack
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum TrackChange {
    /// Fader gain (linear), smoothed.
    Volume(f32),
    /// Resolved VCA gain (linear, see [`TrackDesc::vca_gain`](crate::session::TrackDesc)),
    /// smoothed like the fader.
    VcaGain(f32),
    /// Balance pan (-1..=1), smoothed.
    Pan(f32),
    /// Mute switch.
    Mute(bool),
    /// Solo switch (sources only; ignored for buses and master).
    Solo(bool),
    /// Solo-safe switch ([`TrackDesc::solo_safe`](crate::session::TrackDesc::solo_safe)):
    /// another track's solo does not silence this one.
    SoloSafe(bool),
    /// MIDI offset in milliseconds
    /// ([`TrackDesc::midi_offset_ms`](crate::session::TrackDesc::midi_offset_ms)), clamped to
    /// `-100..=100`; the MIDI clips jump to the new place at once (held notes end).
    MidiOffset(f32),
    /// Mono switch.
    Mono(bool),
    /// Hardware latency in milliseconds
    /// ([`TrackDesc::hardware_latency_ms`](crate::session::TrackDesc::hardware_latency_ms)),
    /// clamped to `0..=500`. The delay compensation is part of the plan, so the audio thread
    /// does not apply it (`false`, as [`MasterStageParam::LimiterOn`]): give it to
    /// [`SessionDesc::apply_plan_change`](crate::session::SessionDesc::apply_plan_change) on
    /// the control thread and, when that returns `true`, compile the session and send the
    /// plan (the compiler reuses the running processors; nothing is allocated or locked on the
    /// audio thread).
    ///
    /// [`MasterStageParam::LimiterOn`]: crate::master_stage::MasterStageParam::LimiterOn
    HardwareLatency(f32),
    /// Host trim and level matching of one insert.
    InsertLevels {
        /// The insert.
        insert: InsertId,
        /// Its trims and matching.
        levels: HostLevels,
    },
    /// Host volume and pitch of the track's instrument.
    InstrumentHost(InstrumentHost),
    /// Host volume and pitch of the instrument in one insert slot: the track's instrument
    /// when `insert` is the first insert of an instrument track (as
    /// [`InstrumentHost`](Self::InstrumentHost)), otherwise an instrument further down the
    /// chain ([`TrackDesc::insert_instruments`](crate::session::TrackDesc::insert_instruments)).
    /// Not applied to an insert that holds no instrument.
    InsertInstrumentHost {
        /// The insert.
        insert: InsertId,
        /// Its host volume and pitch.
        host: InstrumentHost,
    },
    /// Bypass of one insert. An insert whose switch is automated (a switch lane in
    /// [`InsertSlotLanesDesc`](crate::session::InsertSlotLanesDesc) that plays) is switched the
    /// way its lane switches it: passed by its delayed dry signal, so the track keeps its place
    /// in the mix, and taken over by the lane again while the transport rolls and the lane is
    /// read.
    InsertBypass {
        /// The insert.
        insert: InsertId,
        /// Bypassed?
        bypass: bool,
    },
    /// Wet/dry mix of one insert (`0..=1`, as [`InsertDesc::mix`]), cross-faded over the next
    /// block. Only a slot that has its dry path takes it: one compiled with a mix below 1 or
    /// with an automated mix or switch; for any other slot (an instrument too) the change is
    /// not applied and a session with the new mix has to be sent.
    ///
    /// [`InsertDesc::mix`]: crate::session::InsertDesc::mix
    InsertMix {
        /// The insert.
        insert: InsertId,
        /// The mix (`1`: fully wet).
        mix: f32,
    },
    /// Clears the DSP state of one insert ("reset plug-in"): at the start of the next block
    /// the audio thread calls [`Processor::reset`] on it, as
    /// it does on every locate, and that block fades in. Voices, delay lines and tails end;
    /// parameters and the plug-in's state stay. Nothing blocks and nothing is locked.
    InsertReset {
        /// The insert.
        insert: InsertId,
    },
    /// Takes one insert out of the signal path (or puts it back) so that the control side
    /// can work on the plug-in with calls that must not run next to `process` (a hosted
    /// plug-in's deactivate/activate). While suspended the insert is skipped like a bypassed
    /// one; [`MeterBank::insert_suspended`] turns `true` once the audio thread has stopped
    /// calling it, which is when the control side may start. The first block without the
    /// insert fades from its last output to the signal that passes it by; resuming an effect
    /// cross-fades from that signal to the insert's output over [`INSERT_FADE_FRAMES`] frames
    /// (an instrument fades in from silence).
    InsertSuspend {
        /// The insert.
        insert: InsertId,
        /// Suspended?
        suspended: bool,
    },
    /// [`InsertSuspend`](Self::InsertSuspend) for a slot of a clip's own effect chain
    /// ([`TrackDesc::clip_chains`](crate::session::TrackDesc::clip_chains), or
    /// [`TrackDesc::midi_clip_chains`](crate::session::TrackDesc::midi_clip_chains) with
    /// `midi`): the first block without the slot fades from its last output to the signal
    /// that passes it by over [`INSERT_FADE_FRAMES`] frames, resuming cross-fades it in, and
    /// [`MeterBank::insert_suspended`] tells the control side when the audio thread has
    /// stopped calling it. Kept across session updates. Not applied (`false`) when the track
    /// has no chain for that clip or the chain no such slot.
    ClipInsertSuspend {
        /// A MIDI clip's chain (`false`: an audio clip's).
        midi: bool,
        /// Index of the clip in the track's audio clips (MIDI clips with `midi`), as
        /// [`ClipChainDesc::clip`](crate::session::ClipChainDesc::clip).
        clip: usize,
        /// The slot's insert.
        insert: InsertId,
        /// Suspended?
        suspended: bool,
    },
    /// [`InsertMix`](Self::InsertMix) for a slot of a clip's own effect chain, addressed as
    /// [`ClipInsertSuspend`](Self::ClipInsertSuspend): cross-faded over the next block; only
    /// a slot that has its dry path takes it.
    ClipInsertMix {
        /// A MIDI clip's chain (`false`: an audio clip's).
        midi: bool,
        /// Index of the clip in the track's audio clips (MIDI clips with `midi`).
        clip: usize,
        /// The slot's insert.
        insert: InsertId,
        /// The mix (`1`: fully wet).
        mix: f32,
    },
    /// "All notes off" for the track's chain: in front of the
    /// next block's events a note-off for every note the chain holds, then on every channel
    /// sustain off (CC 64), all sound off (CC 120) and all notes off (CC 123). The explicit
    /// note-offs reach instruments that ignore CC 123.
    AllNotesOff,
    /// One value of the console stages of a pattern mixer channel the track plays
    /// ([`PatternConsoleDesc`](crate::session::PatternConsoleDesc)), reached smoothly. Not
    /// applied (`false`) when the track's plan has no console on that channel.
    PatternConsole {
        /// Pattern number.
        pattern: u16,
        /// Mixer channel, `0..MIXER_CHANNELS`.
        channel: u8,
        /// The value.
        param: ConsoleParam,
        /// Its new setting (as [`ConsoleDesc::set`](crate::console::ConsoleDesc::set)).
        value: f32,
    },
    /// One value of the track's console stages ([`crate::console`]), reached smoothly. Not
    /// applied (`false`) on a track whose plan has no console: send a plan with
    /// [`TrackDesc::console`](crate::session::TrackDesc::console) set.
    Console {
        /// The value.
        param: ConsoleParam,
        /// Its new setting (as [`ConsoleDesc::set`](crate::console::ConsoleDesc::set)).
        value: f32,
    },
    /// One value of the master bus stage ([`crate::master_stage`]), reached
    /// smoothly. Not applied (`false`) on a track whose plan has no stage, and for
    /// [`MasterStageParam::LimiterOn`](crate::master_stage::MasterStageParam::LimiterOn),
    /// which changes the latency: send a plan with
    /// [`TrackDesc::master_stage`](crate::session::TrackDesc::master_stage) instead.
    MasterStage {
        /// The value.
        param: crate::master_stage::MasterStageParam,
        /// Its new setting (as [`crate::master_stage::set_param`]).
        value: f32,
    },
    /// The level of this track's send to `destination` (linear, like
    /// [`RouteDesc::gain`](crate::session::RouteDesc::gain); clamped to `±MAX_ROUTE_GAIN`),
    /// reached over one block. Every audio route from this track to `destination` plays it
    /// until the next plan, which plays its stored gain again (send the committed level in
    /// that plan). A level lane that plays overrides it. Not applied (`false`) for a send to
    /// the master track, a destination the plan has no audio route to, or a value that is not
    /// finite: send a plan instead.
    SendGain {
        /// The send's destination track.
        destination: TrackId,
        /// The new level.
        gain: f32,
    },
}

/// Highest pattern mixer channel level (linear).
pub const PATTERN_MIXER_METER_CEILING: f32 = 1.5;

/// One track's console input level since the last take (see [`MeterBank::console_input`]).
#[derive(Debug, Default)]
struct ConsoleInputCell {
    peak: [AtomicU32; 2],
    sum_sq: [AtomicU32; 2],
    frames: AtomicU32,
}

impl ConsoleInputCell {
    /// `([peak; 2], [rms; 2])` since the last take; resets.
    fn take(&self) -> ([f32; 2], [f32; 2]) {
        let frames = self.frames.swap(0, Ordering::Relaxed);
        let mut peak = [0.0; 2];
        let mut rms = [0.0; 2];
        for k in 0..2 {
            peak[k] = f32::from_bits(self.peak[k].swap(0, Ordering::Relaxed));
            let sum = f32::from_bits(self.sum_sq[k].swap(0, Ordering::Relaxed));
            if frames > 0 {
                #[allow(clippy::cast_precision_loss, reason = "a meter average")]
                let mean = sum / frames as f32;
                rms[k] = mean.max(0.0).sqrt();
            }
        }
        (peak, rms)
    }

    /// Adds one block. Real-time safe (lock-free: `fetch_max`, a compare-and-swap loop that
    /// only a concurrent take can make repeat, and `fetch_add`).
    fn add(&self, level: crate::console::InputLevel) {
        if level.frames == 0 {
            return;
        }
        for k in 0..2 {
            let peak = level.peak[k];
            if peak > 0.0 && peak.is_finite() {
                self.peak[k].fetch_max(peak.to_bits(), Ordering::Relaxed);
            }
            let sum = level.sum_sq[k];
            if sum > 0.0 && sum.is_finite() {
                let _ = self.sum_sq[k].fetch_update(Ordering::Relaxed, Ordering::Relaxed, |bits| {
                    Some((f32::from_bits(bits) + sum).to_bits())
                });
            }
        }
        self.frames.fetch_add(level.frames, Ordering::Relaxed);
    }
}

/// The widest MIDI offset either way ([`TrackDesc::midi_offset_ms`](crate::session::TrackDesc::midi_offset_ms)), in ms.
pub const MIDI_OFFSET_MAX_MS: f32 = 100.0;

/// A MIDI offset in frames at `sample_rate`: clamped to [`MIDI_OFFSET_MAX_MS`] either way,
/// rounded to the nearest frame; non-finite reads 0 (-20 ms at 44.1 kHz: -882).
pub fn midi_offset_frames(ms: f32, sample_rate: f64) -> i64 {
    if !ms.is_finite() || !sample_rate.is_finite() {
        return 0;
    }
    let ms = f64::from(ms.clamp(-MIDI_OFFSET_MAX_MS, MIDI_OFFSET_MAX_MS));
    #[allow(clippy::cast_possible_truncation, reason = "at most 100 ms of frames")]
    let frames = (ms / 1000.0 * sample_rate.max(0.0)).round() as i64;
    frames
}

/// The longest hardware latency of a track
/// ([`TrackDesc::hardware_latency_ms`](crate::session::TrackDesc::hardware_latency_ms)), in ms.
pub const HARDWARE_LATENCY_MAX_MS: f32 = 500.0;

/// A track's hardware latency in frames at `sample_rate`: clamped to
/// `0..=`[`HARDWARE_LATENCY_MAX_MS`], rounded to the nearest frame; non-finite reads 0
/// (10 ms at 48 kHz: 480).
#[must_use]
pub fn hardware_latency_frames(ms: f32, sample_rate: f64) -> u32 {
    if !ms.is_finite() || !sample_rate.is_finite() {
        return 0;
    }
    let ms = f64::from(ms.clamp(0.0, HARDWARE_LATENCY_MAX_MS));
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "0..=500 ms of frames"
    )]
    let frames = (ms / 1000.0 * sample_rate.clamp(0.0, 1.0e7)).round() as u32;
    frames
}

/// Averaging time of [`InsertCpu::average_percent`] (seconds).
pub const INSERT_CPU_AVERAGE_SECONDS: f64 = 1.0;
/// Release time constant of [`InsertCpu::peak_percent`] (seconds).
pub const INSERT_CPU_PEAK_RELEASE_SECONDS: f64 = 1.0;

/// Process time of one insert (new in 2.0): how much of the audio it processed the
/// insert's `process` call took, in percent (100 = as long as the audio lasts; a live engine
/// overruns when the whole graph passes 100). Read with [`MeterBank::insert_cpu`] and
/// [`MeterBank::insert_cpu_ranking`].
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct InsertCpu {
    /// Smoothed over about [`INSERT_CPU_AVERAGE_SECONDS`] of audio (an exponential average
    /// weighted by each block's length).
    pub average_percent: f32,
    /// The highest block, falling with a [`INSERT_CPU_PEAK_RELEASE_SECONDS`] time constant.
    pub peak_percent: f32,
}

/// One insert's [`InsertCpu`] cell (one writer: the thread that runs the insert's track).
#[derive(Debug, Default)]
struct InsertCpuCell {
    average: AtomicF32,
    peak: AtomicF32,
}

/// Post-fader peak levels of every track, written by the audio thread once per segment and read
/// by the UI. Obtain it with [`SessionPlan::meters`] before sending the plan.
#[derive(Debug)]
pub struct MeterBank {
    ids: Vec<TrackId>,
    levels: Vec<[AtomicF32; 2]>,
    /// Pre-fader peak levels of every track ([`MeterBank::pre_fader_level`]).
    pre_fader: Vec<[AtomicF32; 2]>,
    /// Post-fader RMS of each track (300 ms integration, linear).
    rms: Vec<[AtomicF32; 2]>,
    /// Post-fader VU reading of each track ([`VU_SECONDS`]
    /// on the mean square, linear RMS).
    vu: Vec<[AtomicF32; 2]>,
    /// Post-fader short-term loudness of each track in LUFS (NaN: not measured).
    short_term: Vec<AtomicF32>,
    /// A reader asked for the track's short-term loudness since the audio thread last looked.
    short_term_wanted: Vec<AtomicBool>,
    /// Each track's sample tap for a live spectrum ([`MeterBank::track_samples`]).
    taps: Vec<SampleTap>,
    /// Gate and compressor reduction of each track's console stages since the last take, in
    /// dB: the bits of a non-negative `f32`, so `fetch_max` keeps the deepest.
    console_reduction: Vec<[AtomicU32; 2]>,
    /// Each track's console input level since the last take: peak (`fetch_max` on the bits
    /// of a non-negative `f32`), sum of squares (`f32` bits) and frames.
    console_input: Vec<ConsoleInputCell>,
    clip_underruns: AtomicU64,
    param_events_dropped: AtomicU64,
    insert_ids: Vec<InsertId>,
    insert_errors: Vec<AtomicU64>,
    /// The audio thread no longer calls the insert ([`TrackChange::InsertSuspend`]).
    insert_suspended: Vec<AtomicBool>,
    /// Matched gain of each insert's host levels, in dB.
    insert_match: Vec<AtomicF32>,
    /// Process time of each insert ([`InsertCpu`]).
    insert_cpu: Vec<InsertCpuCell>,
    /// Channels of each insert's key input bus (`None`: the insert takes no key).
    insert_key_channels: Vec<Option<u32>>,
    /// Peak of each insert's key signal since the last take: the bits of a non-negative
    /// `f32`, whose order is the order of the values, so `fetch_max` keeps the loudest.
    insert_key_peak: Vec<AtomicU32>,
    /// Levels of the cue mixes (left, right).
    cue: [[AtomicF32; 2]; CUE_MIXES],
    /// Levels of the pattern mixer channels (left, right; 0 = master), shared by every pattern
    /// and every track that plays patterns.
    pattern_mixer: [[AtomicF32; 2]; crate::pattern::MIXER_CHANNELS],
    /// Sums of squares of the pattern mixer channels in the segment being processed (the bits
    /// of a non-negative `f32`, so `fetch_max` keeps the loudest player), folded into
    /// `pattern_rms` / `pattern_vu` by the plan after the graph ran.
    pattern_energy: [[AtomicU32; 2]; crate::pattern::MIXER_CHANNELS],
    /// Some player handed in energy since the last fold.
    pattern_energy_pending: AtomicBool,
    /// RMS (300 ms) and VU readings of the pattern mixer channels, shared like `pattern_mixer`.
    pattern_rms: [[AtomicF32; 2]; crate::pattern::MIXER_CHANNELS],
    pattern_vu: [[AtomicF32; 2]; crate::pattern::MIXER_CHANNELS],
    /// Gate and compressor reduction of the pattern mixer channels' console stages since the
    /// last take (dB bits, as `console_reduction`), shared like `pattern_mixer`.
    pattern_console_reduction: [[AtomicU32; 2]; crate::pattern::MIXER_CHANNELS],
    /// Console input level of the pattern mixer channels since the last take, shared alike.
    pattern_console_input: [ConsoleInputCell; crate::pattern::MIXER_CHANNELS],
    /// Automated sends `(source, destination)` and the level each played last (NaN before
    /// its first block).
    send_keys: Vec<(TrackId, TrackId)>,
    send_levels: Vec<AtomicF32>,
    /// The plan's master has a bus stage ([`Self::take_master_stage_reduction`]).
    has_master_stage: bool,
    /// Glue and limiter reduction of the master stage since the last take (dB bits, as
    /// `console_reduction`).
    master_stage_reduction: [AtomicU32; 2],
}

impl MeterBank {
    /// Level (peak with release, linear, behind the mix gain) of cue mix `mix`.
    pub fn cue_level(&self, mix: usize) -> Option<[f32; 2]> {
        self.cue
            .get(mix)
            .map(|l| [l[0].load(Ordering::Relaxed), l[1].load(Ordering::Relaxed)])
    }

    /// `inserts`: every insert with the channels of its key input bus (`None` without one).
    fn new(ids: Vec<TrackId>, inserts: Vec<(InsertId, Option<u32>)>) -> Self {
        let (insert_ids, insert_key_channels): (Vec<InsertId>, Vec<Option<u32>>) =
            inserts.into_iter().unzip();
        let levels = ids
            .iter()
            .map(|_| [AtomicF32::new(0.0), AtomicF32::new(0.0)])
            .collect();
        let pre_fader = ids
            .iter()
            .map(|_| [AtomicF32::new(0.0), AtomicF32::new(0.0)])
            .collect();
        let rms = ids
            .iter()
            .map(|_| [AtomicF32::new(0.0), AtomicF32::new(0.0)])
            .collect();
        let vu = ids
            .iter()
            .map(|_| [AtomicF32::new(0.0), AtomicF32::new(0.0)])
            .collect();
        let console_reduction = ids
            .iter()
            .map(|_| [AtomicU32::new(0), AtomicU32::new(0)])
            .collect();
        let console_input = ids.iter().map(|_| ConsoleInputCell::default()).collect();
        let short_term = ids.iter().map(|_| AtomicF32::new(f32::NAN)).collect();
        let short_term_wanted = ids.iter().map(|_| AtomicBool::new(false)).collect();
        let taps = ids.iter().map(|_| SampleTap::new()).collect();
        Self {
            ids,
            levels,
            pre_fader,
            rms,
            vu,
            short_term,
            short_term_wanted,
            taps,
            console_reduction,
            console_input,
            clip_underruns: AtomicU64::new(0),
            param_events_dropped: AtomicU64::new(0),
            insert_errors: insert_ids.iter().map(|_| AtomicU64::new(0)).collect(),
            insert_suspended: insert_ids.iter().map(|_| AtomicBool::new(false)).collect(),
            insert_match: insert_ids.iter().map(|_| AtomicF32::new(0.0)).collect(),
            insert_cpu: insert_ids
                .iter()
                .map(|_| InsertCpuCell::default())
                .collect(),
            insert_key_peak: insert_ids.iter().map(|_| AtomicU32::new(0)).collect(),
            insert_key_channels,
            insert_ids,
            cue: core::array::from_fn(|_| [AtomicF32::new(0.0), AtomicF32::new(0.0)]),
            pattern_mixer: core::array::from_fn(|_| [AtomicF32::new(0.0), AtomicF32::new(0.0)]),
            pattern_energy: core::array::from_fn(|_| [AtomicU32::new(0), AtomicU32::new(0)]),
            pattern_energy_pending: AtomicBool::new(false),
            pattern_rms: core::array::from_fn(|_| [AtomicF32::new(0.0), AtomicF32::new(0.0)]),
            pattern_vu: core::array::from_fn(|_| [AtomicF32::new(0.0), AtomicF32::new(0.0)]),
            pattern_console_reduction: core::array::from_fn(|_| {
                [AtomicU32::new(0), AtomicU32::new(0)]
            }),
            pattern_console_input: core::array::from_fn(|_| ConsoleInputCell::default()),
            send_keys: Vec::new(),
            send_levels: Vec::new(),
            has_master_stage: false,
            master_stage_reduction: [AtomicU32::new(0), AtomicU32::new(0)],
        }
    }

    /// The deepest glue compressor and limiter gain reduction (dB, 0 or more) of the master
    /// bus stage since the last take, reset to 0 by the take. `None` when the
    /// plan's master has no stage.
    pub fn take_master_stage_reduction(&self) -> Option<(f32, f32)> {
        if !self.has_master_stage {
            return None;
        }
        let slot = &self.master_stage_reduction;
        Some((
            f32::from_bits(slot[0].swap(0, Ordering::Relaxed)),
            f32::from_bits(slot[1].swap(0, Ordering::Relaxed)),
        ))
    }

    /// Raises the master stage's reduction to `(glue_db, limiter_db)`. Real-time safe.
    pub(crate) fn raise_master_stage_reduction(&self, reduction: (f32, f32)) {
        for (cell, db) in self
            .master_stage_reduction
            .iter()
            .zip([reduction.0, reduction.1])
        {
            if db > 0.0 && db.is_finite() {
                cell.fetch_max(db.to_bits(), Ordering::Relaxed);
            }
        }
    }

    /// Level (peak with release, linear, at most [`PATTERN_MIXER_METER_CEILING`]) of pattern
    /// mixer channel `channel` (0 = master, then the insert channels), left and right. The
    /// channel is measured behind its inserts, EQ, fader and pan; a muted channel reads zero.
    /// One set of meters serves all patterns, as in the legacy pattern mixer: what is shown is
    /// whatever plays.
    pub fn pattern_mixer_level(&self, channel: usize) -> Option<[f32; 2]> {
        self.pattern_mixer
            .get(channel)
            .map(|l| [l[0].load(Ordering::Relaxed), l[1].load(Ordering::Relaxed)])
    }

    /// Post-fader RMS of pattern mixer channel `channel` (linear, left and right), integrated
    /// over about 300 ms ([`DEFAULT_RMS_SECONDS`](crate::mixer::meter::DEFAULT_RMS_SECONDS))
    /// at the point [`pattern_mixer_level`](Self::pattern_mixer_level) reads (behind inserts,
    /// EQ, fader and pan; 0 = master, then the insert channels). Like the peak meters, one set
    /// serves all patterns and every track that plays them: in a block where several tracks
    /// play the channel, the loudest counts. Updated once per audio block; reading does not
    /// consume it. `None` past the last channel.
    pub fn pattern_mixer_rms(&self, channel: usize) -> Option<[f32; 2]> {
        self.pattern_rms
            .get(channel)
            .map(|l| [l[0].load(Ordering::Relaxed), l[1].load(Ordering::Relaxed)])
    }

    /// VU reading of pattern mixer channel `channel` (linear RMS, left and right) at the same
    /// point as [`pattern_mixer_rms`](Self::pattern_mixer_rms), with the VU ballistics of the
    /// track meter [`vu`](Self::vu) ([`VU_SECONDS`]). The 0 VU
    /// reference is the reader's. `None` past the last channel.
    pub fn pattern_mixer_vu(&self, channel: usize) -> Option<[f32; 2]> {
        self.pattern_vu
            .get(channel)
            .map(|l| [l[0].load(Ordering::Relaxed), l[1].load(Ordering::Relaxed)])
    }

    /// Audio thread: hands in a pattern player's sums of squares for the segment (the loudest
    /// player of the segment counts). Real-time safe: no atomic operation for a silent channel.
    pub(crate) fn add_pattern_mixer_energy(
        &self,
        energy: &[[f64; 2]; crate::pattern::MIXER_CHANNELS],
    ) {
        let mut any = false;
        for (slot, energy) in self.pattern_energy.iter().zip(energy) {
            for (cell, e) in slot.iter().zip(energy) {
                #[allow(
                    clippy::cast_possible_truncation,
                    reason = "meter energy; f32 precision is sufficient"
                )]
                let e = *e as f32;
                if e > 0.0 && e.is_finite() {
                    cell.fetch_max(e.to_bits(), Ordering::Relaxed);
                    any = true;
                }
            }
        }
        if any {
            self.pattern_energy_pending.store(true, Ordering::Relaxed);
        }
    }

    /// Audio thread, after the graph ran: moves the segment's energies into `out` and resets
    /// them; `false` (and `out` untouched) when no player handed any in. Real-time safe.
    fn take_pattern_mixer_energy(
        &self,
        out: &mut [[f64; 2]; crate::pattern::MIXER_CHANNELS],
    ) -> bool {
        if !self.pattern_energy_pending.swap(false, Ordering::Relaxed) {
            return false;
        }
        for (slot, out) in self.pattern_energy.iter().zip(out.iter_mut()) {
            for (cell, out) in slot.iter().zip(out.iter_mut()) {
                *out = f64::from(f32::from_bits(cell.swap(0, Ordering::Relaxed)));
            }
        }
        true
    }

    /// Audio thread: publishes the pattern mixer channels' RMS and VU mean squares.
    fn store_pattern_mixer_rms_vu(
        &self,
        rms: &[[f64; 2]; crate::pattern::MIXER_CHANNELS],
        vu: &[[f64; 2]; crate::pattern::MIXER_CHANNELS],
    ) {
        #[allow(
            clippy::cast_possible_truncation,
            reason = "meter readout; f32 precision is sufficient"
        )]
        let level = |ms: f64| ms.max(0.0).sqrt() as f32;
        for (cells, values) in self
            .pattern_rms
            .iter()
            .zip(rms)
            .chain(self.pattern_vu.iter().zip(vu))
        {
            for (cell, ms) in cells.iter().zip(values) {
                cell.store(level(*ms), Ordering::Relaxed);
            }
        }
    }

    /// Audio thread: folds the block peaks of a pattern player into the channel levels after
    /// letting them fall by `release` (the factor for the frames the block covered).
    pub(crate) fn publish_pattern_mixer(
        &self,
        peaks: &[[f32; 2]; crate::pattern::MIXER_CHANNELS],
        release: f32,
    ) {
        for (slot, peak) in self.pattern_mixer.iter().zip(peaks) {
            for (level, block) in slot.iter().zip(peak) {
                let held = level.load(Ordering::Relaxed) * release;
                let next = held.max(*block).min(PATTERN_MIXER_METER_CEILING);
                level.store(
                    if next < crate::mixer::meter::METER_FLOOR {
                        0.0
                    } else {
                        next
                    },
                    Ordering::Relaxed,
                );
            }
        }
    }

    /// Drops every track and cue level to zero (device stop: the UI must not keep showing the
    /// last level of a stream that is gone). The audio thread's own meter state is reset by
    /// [`EngineHandle::reset_meters`](crate::EngineHandle::reset_meters).
    pub fn clear_levels(&self) {
        for slot in self
            .levels
            .iter()
            .chain(self.pre_fader.iter())
            .chain(self.rms.iter())
            .chain(self.vu.iter())
            .chain(self.cue.iter())
            .chain(self.pattern_mixer.iter())
            .chain(self.pattern_rms.iter())
            .chain(self.pattern_vu.iter())
        {
            slot[0].store(0.0, Ordering::Relaxed);
            slot[1].store(0.0, Ordering::Relaxed);
        }
        for slot in &self.short_term {
            slot.store(f32::NAN, Ordering::Relaxed);
        }
    }

    /// Track ids, in the plan's track order.
    pub fn ids(&self) -> &[TrackId] {
        &self.ids
    }

    /// Meter level (peak with release, linear) of `id`, left and right.
    pub fn level(&self, id: TrackId) -> Option<[f32; 2]> {
        let index = self.ids.iter().position(|t| *t == id)?;
        self.levels
            .get(index)
            .map(|l| [l[0].load(Ordering::Relaxed), l[1].load(Ordering::Relaxed)])
    }

    /// Pre-fader peak level (peak with release, linear) of `id`, left and right: the track's
    /// signal after its inserts, mute and solo, before fader, pan and VCA. Read like
    /// [`level`](Self::level): reading does not consume it, any number of readers see the same
    /// value. `None` for a track the plan does not have.
    pub fn pre_fader_level(&self, id: TrackId) -> Option<[f32; 2]> {
        let index = self.ids.iter().position(|t| *t == id)?;
        self.pre_fader
            .get(index)
            .map(|l| [l[0].load(Ordering::Relaxed), l[1].load(Ordering::Relaxed)])
    }

    /// Audio thread: the pre-fader peak of the track at `index`.
    fn store_pre_fader(&self, index: usize, levels: [f32; 2]) {
        if let Some(slot) = self.pre_fader.get(index) {
            slot[0].store(levels[0], Ordering::Relaxed);
            slot[1].store(levels[1], Ordering::Relaxed);
        }
    }

    /// Post-fader RMS of `id` (linear, left and right), integrated over about 300 ms
    /// (exponential, [`DEFAULT_RMS_SECONDS`](crate::mixer::meter::DEFAULT_RMS_SECONDS)) at the
    /// same point as [`level`](Self::level). Reading does not consume it.
    pub fn rms(&self, id: TrackId) -> Option<[f32; 2]> {
        let index = self.ids.iter().position(|t| *t == id)?;
        self.rms
            .get(index)
            .map(|l| [l[0].load(Ordering::Relaxed), l[1].load(Ordering::Relaxed)])
    }

    /// Post-fader VU reading of `id` (linear RMS, left and right) at the same point as
    /// [`rms`](Self::rms), with VU ballistics: a step reaches 99 % of its final reading in
    /// about 300 ms and falls back on the same curve
    /// ([`VU_SECONDS`]). The 0 VU reference is the reader's.
    /// Reading does not consume it.
    pub fn vu(&self, id: TrackId) -> Option<[f32; 2]> {
        let index = self.ids.iter().position(|t| *t == id)?;
        self.vu
            .get(index)
            .map(|l| [l[0].load(Ordering::Relaxed), l[1].load(Ordering::Relaxed)])
    }

    /// Post-fader short-term loudness of `id` in LUFS: the K-weighted level of the last 3 s
    /// (ITU-R BS.1770-4, EBU Tech 3341) at the same point as [`rms`](Self::rms), updated ten
    /// times a second. Reading does not consume it.
    ///
    /// The measurement is opt-in by reading: a track is measured only while someone calls this
    /// for it, and stops about 5 s after the last call (its next reading then comes after 3 s
    /// of audio again). So the first calls return `None`, as do silence and a track not in
    /// the plan. A track nobody reads costs the audio thread one relaxed load per block.
    pub fn short_term_lufs(&self, id: TrackId) -> Option<f32> {
        let index = self.ids.iter().position(|t| *t == id)?;
        if let Some(wanted) = self.short_term_wanted.get(index) {
            wanted.store(true, Ordering::Relaxed);
        }
        self.short_term
            .get(index)
            .map(|v| v.load(Ordering::Relaxed))
            .filter(|v| v.is_finite())
    }

    /// Whether a reader asked for track `index`'s short-term loudness since the last call
    /// (clears the request). Real-time safe: a relaxed load, and a swap only when asked.
    fn take_short_term_wanted(&self, index: usize) -> bool {
        self.short_term_wanted.get(index).is_some_and(|wanted| {
            wanted.load(Ordering::Relaxed) && wanted.swap(false, Ordering::Relaxed)
        })
    }

    /// The sample tap of `id`.
    fn track_tap(&self, id: TrackId) -> Option<&SampleTap> {
        let index = self.ids.iter().position(|t| *t == id)?;
        self.taps.get(index)
    }

    /// The sample tap of track `index`.
    fn tap(&self, index: usize) -> Option<&SampleTap> {
        self.taps.get(index)
    }

    /// Stores track `index`'s short-term loudness (`None`: not measured).
    fn store_short_term(&self, index: usize, lufs: Option<f32>) {
        if let Some(slot) = self.short_term.get(index) {
            slot.store(lufs.unwrap_or(f32::NAN), Ordering::Relaxed);
        }
    }

    /// Clip reads that hit a streaming underrun (silence was played).
    pub fn clip_underruns(&self) -> u64 {
        self.clip_underruns.load(Ordering::Relaxed)
    }

    /// Automation parameter events that did not fit a track's event buffer
    /// ([`TRACK_EVENT_CAPACITY`]). A dropped value is sent again at the next grid position, so
    /// the automation gets coarser, never stuck.
    pub fn param_events_dropped(&self) -> u64 {
        self.param_events_dropped.load(Ordering::Relaxed)
    }

    /// Blocks in which insert `id` returned [`ProcessStatus::Error`] (a crashed or failing
    /// plug-in; it has silenced its output). `None` when the insert is not in the plan.
    pub fn insert_errors(&self, id: InsertId) -> Option<u64> {
        let index = self.insert_ids.iter().position(|i| *i == id)?;
        self.insert_errors
            .get(index)
            .map(|count| count.load(Ordering::Relaxed))
    }

    /// Every insert that reported an error so far, with its error block count.
    pub fn failed_inserts(&self) -> Vec<(InsertId, u64)> {
        self.insert_ids
            .iter()
            .zip(&self.insert_errors)
            .map(|(id, count)| (*id, count.load(Ordering::Relaxed)))
            .filter(|(_, count)| *count > 0)
            .collect()
    }

    /// The gain level matching currently applies behind insert `id`, in dB (0 without
    /// matching): what the project saves as the slot's matched level.
    pub fn insert_matched_db(&self, id: InsertId) -> Option<f32> {
        let index = self.insert_ids.iter().position(|i| *i == id)?;
        self.insert_match
            .get(index)
            .map(|v| v.load(Ordering::Relaxed))
    }

    /// `true` once the audio thread has taken insert `id` out of the signal path
    /// ([`TrackChange::InsertSuspend`]): from then on it does not call the processor until
    /// the insert is resumed. `None` when the insert is not in the plan.
    pub fn insert_suspended(&self, id: InsertId) -> Option<bool> {
        let index = self.insert_ids.iter().position(|i| *i == id)?;
        self.insert_suspended
            .get(index)
            .map(|flag| flag.load(Ordering::Acquire))
    }

    fn set_insert_suspended(&self, index: usize, suspended: bool) {
        if let Some(flag) = self.insert_suspended.get(index) {
            flag.store(suspended, Ordering::Release);
        }
    }

    pub(crate) fn store_insert_match(&self, index: usize, db: f32) {
        if let Some(slot) = self.insert_match.get(index) {
            slot.store(db, Ordering::Relaxed);
        }
    }

    /// The linear peak of the key (sidechain) signal insert `id` received since the last
    /// take, reset to 0 by the take (legacy editor status `SC <dB>`). `None` when the insert
    /// takes no key input or is not in the plan.
    pub fn take_insert_key_peak(&self, id: InsertId) -> Option<f32> {
        let index = self.insert_ids.iter().position(|i| *i == id)?;
        self.insert_key_channels.get(index).copied().flatten()?;
        self.insert_key_peak
            .get(index)
            .map(|peak| f32::from_bits(peak.swap(0, Ordering::Relaxed)))
    }

    /// Channels of insert `id`'s key input bus (0: a key bus without channels, legacy
    /// "SC BUS OFF"); `None` when the insert takes no key input or is not in the plan.
    pub fn insert_key_channels(&self, id: InsertId) -> Option<u32> {
        let index = self.insert_ids.iter().position(|i| *i == id)?;
        self.insert_key_channels.get(index).copied().flatten()
    }

    /// Raises insert `index`'s key peak to `peak` (linear, non-negative). Real-time safe.
    pub(crate) fn raise_insert_key_peak(&self, index: usize, peak: f32) {
        if let Some(slot) = self.insert_key_peak.get(index)
            && peak > 0.0
            && peak.is_finite()
        {
            slot.fetch_max(peak.to_bits(), Ordering::Relaxed);
        }
    }

    /// Process time of insert `id` ([`InsertCpu`]); zero before its first block. `None` when
    /// the insert is not in the plan. Lock-free; any thread.
    pub fn insert_cpu(&self, id: InsertId) -> Option<InsertCpu> {
        let index = self.insert_ids.iter().position(|i| *i == id)?;
        self.insert_cpu.get(index).map(|cell| InsertCpu {
            average_percent: cell.average.load(Ordering::Relaxed),
            peak_percent: cell.peak.load(Ordering::Relaxed),
        })
    }

    /// Every insert of the plan with its [`InsertCpu`], the heaviest (highest average, then
    /// highest peak) first: the "CPU by plug-in" list. Allocates; not for the audio thread.
    pub fn insert_cpu_ranking(&self) -> Vec<(InsertId, InsertCpu)> {
        let mut list: Vec<(InsertId, InsertCpu)> = self
            .insert_ids
            .iter()
            .zip(&self.insert_cpu)
            .map(|(id, cell)| {
                (
                    *id,
                    InsertCpu {
                        average_percent: cell.average.load(Ordering::Relaxed),
                        peak_percent: cell.peak.load(Ordering::Relaxed),
                    },
                )
            })
            .collect();
        list.sort_by(|a, b| {
            b.1.average_percent
                .total_cmp(&a.1.average_percent)
                .then(b.1.peak_percent.total_cmp(&a.1.peak_percent))
        });
        list
    }

    /// Adds one `process` call of insert `index`: it took `busy` for `frames` frames at
    /// `sample_rate`. Real-time safe (two relaxed loads and stores, no allocation).
    pub(crate) fn note_insert_time(
        &self,
        index: usize,
        busy: core::time::Duration,
        frames: u32,
        sample_rate: f64,
    ) {
        let Some(cell) = self.insert_cpu.get(index) else {
            return;
        };
        if frames == 0 || sample_rate.is_nan() || sample_rate <= 0.0 {
            return;
        }
        let span = f64::from(frames) / sample_rate;
        let percent = busy.as_secs_f64() / span * 100.0;
        if !percent.is_finite() {
            return;
        }
        let weight = (span / INSERT_CPU_AVERAGE_SECONDS).min(1.0);
        let average = f64::from(cell.average.load(Ordering::Relaxed));
        let fall = (-span / INSERT_CPU_PEAK_RELEASE_SECONDS).exp();
        let peak = (f64::from(cell.peak.load(Ordering::Relaxed)) * fall).max(percent);
        #[allow(
            clippy::cast_possible_truncation,
            reason = "a display value; f32 precision is plenty"
        )]
        {
            cell.average.store(
                (average + (percent - average) * weight) as f32,
                Ordering::Relaxed,
            );
            cell.peak.store(peak as f32, Ordering::Relaxed);
        }
    }

    fn insert_failed(&self, index: usize) {
        if let Some(count) = self.insert_errors.get(index) {
            count.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The deepest gate and compressor gain reduction (dB, 0 or more) of track `id`'s console
    /// stages since the last take, reset to 0 by the take. `(0, 0)` for a track without
    /// console stages or with both off; `None` when the track is not in the plan.
    pub fn take_console_reduction(&self, id: TrackId) -> Option<(f32, f32)> {
        let index = self.ids.iter().position(|i| *i == id)?;
        let slot = self.console_reduction.get(index)?;
        Some((
            f32::from_bits(slot[0].swap(0, Ordering::Relaxed)),
            f32::from_bits(slot[1].swap(0, Ordering::Relaxed)),
        ))
    }

    /// The deepest gate and compressor gain reduction (dB, 0 or more) of the console stages of
    /// pattern mixer channel `channel` (0 = master) since the last take, reset by the take.
    /// Shared by every pattern and every track that plays one, like the channel levels: the
    /// window shows the pattern that plays. `None` past the last channel.
    pub fn take_pattern_console_reduction(&self, channel: usize) -> Option<(f32, f32)> {
        let slot = self.pattern_console_reduction.get(channel)?;
        Some((
            f32::from_bits(slot[0].swap(0, Ordering::Relaxed)),
            f32::from_bits(slot[1].swap(0, Ordering::Relaxed)),
        ))
    }

    /// The input level of track `id`'s console strip (after trim and polarity) since the last
    /// take, reset by the take: `([peak; 2], [rms; 2])`, linear, left and right (a mono track
    /// reads the same on both). The peak is the highest sample since the last take, so a
    /// transient between two reads is not lost; the RMS covers every frame since then. An audio
    /// or instrument track without console stages reads its signal at the same point (behind
    /// the chain input gain, before the inserts; behind the instrument on an instrument track).
    /// Zeros for a bus or before a block has played; `None` when the track is not in the
    /// plan.
    pub fn console_input(&self, id: TrackId) -> Option<([f32; 2], [f32; 2])> {
        let index = self.ids.iter().position(|i| *i == id)?;
        Some(self.console_input.get(index)?.take())
    }

    /// The input level of the console stages of pattern mixer channel `channel` (0 = master,
    /// after trim and polarity) since the last take, reset by the take, as
    /// [`Self::console_input`] reads a track's. Shared by every pattern and every track that
    /// plays one, like the channel levels. Zeros on a channel without a console; `None` past
    /// the last channel.
    pub fn pattern_console_input(&self, channel: usize) -> Option<([f32; 2], [f32; 2])> {
        Some(self.pattern_console_input.get(channel)?.take())
    }

    /// Adds one block of track `index`'s console input level. Real-time safe (lock-free:
    /// `fetch_max`, a compare-and-swap loop that only a concurrent take can make repeat, and
    /// `fetch_add`).
    pub(crate) fn add_console_input(&self, index: usize, level: crate::console::InputLevel) {
        if let Some(cell) = self.console_input.get(index) {
            cell.add(level);
        }
    }

    /// Adds one block of pattern mixer channel `channel`'s console input level. Real-time
    /// safe, as [`Self::add_console_input`].
    pub(crate) fn add_pattern_console_input(
        &self,
        channel: usize,
        level: crate::console::InputLevel,
    ) {
        if let Some(cell) = self.pattern_console_input.get(channel) {
            cell.add(level);
        }
    }

    /// The level the automated send from `source` to `destination` played in the last block
    /// (linear, like the route gain), for the mixer's send knob to follow its lane. `None`
    /// when the send has no lane in this plan or has not played yet.
    pub fn send_level(&self, source: TrackId, destination: TrackId) -> Option<f32> {
        let index = self
            .send_keys
            .iter()
            .position(|k| *k == (source, destination))?;
        let level = self.send_levels.get(index)?.load(Ordering::Relaxed);
        (!level.is_nan()).then_some(level)
    }

    /// Stores the level automated send `index` played. Real-time safe.
    pub(crate) fn set_send_level(&self, index: usize, level: f32) {
        if let Some(cell) = self.send_levels.get(index) {
            cell.store(level, Ordering::Relaxed);
        }
    }

    /// The bank with a level cell for each automated send. Allocates.
    fn with_sends(mut self, keys: Vec<(TrackId, TrackId)>) -> Self {
        self.send_levels = keys.iter().map(|_| AtomicF32::new(f32::NAN)).collect();
        self.send_keys = keys;
        self
    }

    /// Raises track `index`'s console reduction to `(gate_db, comp_db)`. Real-time safe.
    pub(crate) fn raise_console_reduction(&self, index: usize, reduction: (f32, f32)) {
        let Some(slot) = self.console_reduction.get(index) else {
            return;
        };
        for (cell, db) in slot.iter().zip([reduction.0, reduction.1]) {
            if db > 0.0 && db.is_finite() {
                cell.fetch_max(db.to_bits(), Ordering::Relaxed);
            }
        }
    }

    /// Raises pattern mixer channel `channel`'s console reduction. Real-time safe.
    pub(crate) fn raise_pattern_console_reduction(&self, channel: usize, reduction: (f32, f32)) {
        let Some(slot) = self.pattern_console_reduction.get(channel) else {
            return;
        };
        for (cell, db) in slot.iter().zip([reduction.0, reduction.1]) {
            if db > 0.0 && db.is_finite() {
                cell.fetch_max(db.to_bits(), Ordering::Relaxed);
            }
        }
    }

    fn store(&self, index: usize, levels: [f32; 2], rms: [f32; 2], vu: [f32; 2]) {
        if let Some(slot) = self.levels.get(index) {
            slot[0].store(levels[0], Ordering::Relaxed);
            slot[1].store(levels[1], Ordering::Relaxed);
        }
        if let Some(slot) = self.rms.get(index) {
            slot[0].store(rms[0], Ordering::Relaxed);
            slot[1].store(rms[1], Ordering::Relaxed);
        }
        if let Some(slot) = self.vu.get(index) {
            slot[0].store(vu[0], Ordering::Relaxed);
            slot[1].store(vu[1], Ordering::Relaxed);
        }
    }
}

/// A compiled parameter automation lane with its send state.
pub(crate) struct ParamLane {
    pub(crate) param: ParamId,
    pub(crate) lane: AutomationLane,
    /// Last value sent (`None`: send at the next opportunity).
    pub(crate) last: Option<f32>,
    /// Write pass of the lane ([`lane_write`]).
    pub(crate) writer: LaneWriter,
    /// Touch key of a lane the track may write: its mode writes and the control side named
    /// the parameter ([`crate::modulation::ModulationDesc::bases`]).
    pub(crate) key: Option<i32>,
    /// Steps of a stepped parameter (0 = continuous), from the session lane
    /// ([`AutomationLane::steps`]); kept here because a write pass swaps the lane.
    pub(crate) steps: u32,
}

/// One insert slot of a compiled track.
pub(crate) struct InsertSlot {
    pub(crate) id: InsertId,
    /// `None` until the engine moves the running instance in (or when it was not found).
    pub(crate) processor: Option<Box<dyn Processor>>,
    pub(crate) bypass: bool,
    pub(crate) aux_inputs: usize,
    /// The track's key bus the insert hears ([`crate::session::TrackDesc::insert_keys`]).
    pub(crate) key_bus: usize,
    /// Channels of the key (sidechain) input bus the insert declares; 0 without one.
    pub(crate) key_channels: u32,
    pub(crate) param_lanes: Vec<ParamLane>,
    /// Latency the insert adds to the track, in frames (0 when bypassed at compile time).
    pub(crate) latency: u32,
    /// The handle of a lent instance: the processor returns there when the insert retires.
    pub(crate) home: Option<InsertInstance>,
    /// An engine-made processor's compiler: the processor parks there when it retires while
    /// its track is deactivated ([`parked`]).
    pub(crate) parked: Option<Arc<ParkedInserts>>,
    /// Slot in the meter bank's insert table.
    pub(crate) status: usize,
    /// Click guard state: the insert failed its last block, and the last samples it produced.
    pub(crate) guard: InsertGuard,
    /// Host trim and level matching around the insert.
    pub(crate) levels: Option<HostLevelsRt>,
    /// The processor is reset in front of its next block ([`TrackChange::InsertReset`]).
    pub(crate) reset: bool,
    /// The insert is out of the signal path ([`TrackChange::InsertSuspend`]).
    pub(crate) suspended: bool,
    /// Suspended: the next block is the first one without the insert, and it fades from the
    /// insert's last output to the signal that passes it by. Not suspended: the insert's next
    /// run is its first since it was resumed, and an effect cross-fades from the signal that
    /// passed it by to its output.
    pub(crate) suspend_fade: bool,
    /// Wet/dry mix of the slot ([`InsertDesc::mix`](crate::session::InsertDesc::mix)).
    pub(crate) mix: f32,
    /// The slot's dry path; `None` for a fully wet slot and for an instrument, unless a lane
    /// automates the slot.
    pub(crate) dry: Option<DryMix>,
    /// What an effect slot without a dry path of its own plays while it keeps failing: its
    /// input, delayed by its latency (legacy: a faulted plug-in's slot is passed so the audio
    /// keeps playing). Captured only while the slot faults. `None` for instruments.
    pub(crate) fallback: Option<DryMix>,
    /// Automation of the slot's mix and switch.
    pub(crate) auto: Option<SlotAutomation>,
    /// MIDI input channel of a track insert behind the first one (the first one's is
    /// [`TrackState::midi_filter`]).
    pub(crate) midi_filter: Option<midi_filter::MidiChannelFilter>,
    /// What the insert sends out replaces the track's MIDI for the inserts behind it
    /// ([`InsertDesc::midi_out`](crate::session::InsertDesc::midi_out)): it sends MIDI, hears
    /// every channel and hears the track's stream unadapted.
    pub(crate) passes_midi: bool,
    /// What the insert sends out also goes to another track
    /// ([`TrackDesc::midi_port`]).
    pub(crate) sends_port: bool,
    /// When the slot is left out while its input is quiet (never for an instrument).
    pub(crate) idle: IdleSkip,
    /// The processor's tail, for [`IdleSkip::leaves_out`].
    pub(crate) tail: Tail,
    /// Quiet blocks in a row; carried across plan swaps.
    pub(crate) quiet_blocks: u32,
    /// Left out since an earlier block: stays out until a block that is not quiet (a shorter
    /// segment, which makes the tail longer in blocks, does not wake it).
    pub(crate) asleep: bool,
    /// The slot's own output behind quiet input ([`IdleSkip::output_rests`]); carried across
    /// plan swaps.
    pub(crate) ring: crate::session::IdleRing,
    /// An instrument behind the first insert: its own MPE adaptation and host controls
    /// ([`TrackDesc::insert_instruments`](crate::session::TrackDesc::insert_instruments)).
    pub(crate) instrument: Option<Box<SlotInstrumentRt>>,
    /// The scale of an effect that plays the notes it hears ([`TrackDesc::tunings`]); an
    /// instrument has its own ([`TrackState::tuning`], [`SlotInstrumentRt::tuning`]).
    pub(crate) tuning: Option<Box<tuning::EffectTuning>>,
    /// The key input of a pattern chain slot with sidechain sources (its buffer, mixed in
    /// front of the chain each block); `None` everywhere else (a track insert hears the
    /// track's sidechain bus).
    pub(crate) key: Option<Box<pattern_fx::PatternKey>>,
    /// One channel at the block size for a slot whose key bus is mono: a wider key is folded
    /// into it as the average of its channels (`process::fold_key`); `None` otherwise.
    pub(crate) key_fold: Option<AudioBuffer>,
    /// The key of a keyed track slot behind latent inserts of its own track, held back by
    /// their latency: the track's sidechain bus is aligned with the track's input, and the
    /// main signal reaches the slot that much later. `None` when nothing in front is latent.
    pub(crate) key_delay: Option<KeyDelay>,
}

/// The sidechain key of a track slot, delayed by the latency of the inserts in front of the
/// slot so it meets the main input at the same sample. All memory is allocated in
/// [`KeyDelay::new`]; [`KeyDelay::delay`] is real-time safe.
pub(crate) struct KeyDelay {
    /// The delayed key of the current block (the stereo sidechain bus, a block long).
    buffer: AudioBuffer,
    line: DelayLine,
}

impl KeyDelay {
    /// A delay of `frames` frames for blocks of up to `max` frames; `None` for no delay.
    /// Allocates.
    fn new(frames: u32, max: usize) -> Option<Self> {
        let frames = usize::try_from(frames).unwrap_or(0);
        (frames > 0).then(|| Self {
            buffer: AudioBuffer::new(2, max.max(1)),
            line: DelayLine::new(2, frames),
        })
    }

    /// The key `frames` frames late (a longer block is cut to the buffer). Real-time safe.
    pub(crate) fn delay<'a>(&'a mut self, key: &AudioView<'_>) -> AudioView<'a> {
        let frames = key.frames().min(self.buffer.capacity());
        self.buffer.set_frames(frames);
        for ch in 0..self.buffer.num_channels() {
            let out = self.buffer.channel_mut(ch);
            match key.get_channel(ch) {
                Some(samples) => out.copy_from_slice(&samples[..frames]),
                None => out.fill(0.0),
            }
        }
        self.line.process(&mut self.buffer, 0, frames);
        self.buffer.view()
    }
}

/// The mono fold buffer of a slot whose key bus has `key_channels` channels.
fn key_fold(key_channels: u32, max: usize) -> Option<AudioBuffer> {
    (key_channels == 1).then(|| AudioBuffer::new(1, max.max(1)))
}

/// Audio-thread state of an instrument behind a track's first insert.
pub(crate) struct SlotInstrumentRt {
    /// Its MPE adaptation, with its own view of what the stream announced.
    pub(crate) mpe: Option<MpeSlotRt>,
    /// Its host volume and pitch.
    pub(crate) host: Option<InstrumentHostRt>,
    /// Its scale ([`TrackDesc::tunings`]).
    pub(crate) tuning: Option<Box<tuning::TuningRt>>,
    /// Automation of its host volume (only when it plays: lanes on, points present).
    pub(crate) volume_lane: Option<AutomationLane>,
    /// Automation of its host pitch (as `volume_lane`).
    pub(crate) pitch_lane: Option<AutomationLane>,
    /// The slot's position in the chain when the track's mode writes: its lanes are keyed
    /// `parameter_key(position, -102 / -103)`, as the chain's first instrument's are at 0.
    pub(crate) writes_at: Option<i32>,
    /// Passes of the volume and pitch lanes (a track whose mode writes).
    pub(crate) volume_writer: LaneWriter,
    pub(crate) pitch_writer: LaneWriter,
}

impl SlotInstrumentRt {
    /// `writes_at`: the slot's position when the track's mode writes; its lanes are then kept
    /// with or without points (room reserved for the pass), as the first instrument's are.
    fn new(
        desc: &crate::session::InsertInstrumentDesc,
        tunings: &[crate::session::InstrumentTuning],
        sample_rate: f64,
        lanes_play: bool,
        writes_at: Option<i32>,
    ) -> Self {
        let kept = |lane: &Option<AutomationLane>| {
            if writes_at.is_some() {
                lane.clone().map(|mut lane| {
                    lane.reserve_realtime();
                    lane
                })
            } else {
                lane.clone().filter(|l| lanes_play && !l.is_empty())
            }
        };
        let volume_lane = kept(&desc.volume_lane);
        let pitch_lane = kept(&desc.pitch_lane);
        // Automated controls need the host even at their neutral values.
        let automated = volume_lane.is_some() || pitch_lane.is_some();
        Self {
            mpe: desc.mpe.map(MpeSlotRt::new),
            host: desc
                .host
                .or_else(|| automated.then(InstrumentHost::default))
                .map(|settings| InstrumentHostRt::new(settings, sample_rate)),
            tuning: tuning::TuningRt::find(tunings, desc.insert),
            volume_lane,
            pitch_lane,
            writes_at,
            volume_writer: LaneWriter::new(),
            pitch_writer: LaneWriter::new(),
        }
    }

    /// Lanes it may write (a track whose mode writes).
    pub(crate) fn writable_lanes(&self) -> usize {
        if self.writes_at.is_none() {
            return 0;
        }
        usize::from(self.volume_lane.is_some()) + usize::from(self.pitch_lane.is_some())
    }

    /// Sets its host volume and pitch from the control side (the mixer's slot controls).
    /// Real-time safe.
    pub(crate) fn set_host(&mut self, settings: InstrumentHost, sample_rate: f64) {
        match self.host.as_mut() {
            Some(running) => running.set(settings),
            None => self.host = Some(InstrumentHostRt::new(settings, sample_rate)),
        }
    }

    /// While the transport rolls, sets the host volume and pitch from the lanes' values at
    /// `beats` (a control whose lane has no value there keeps its setting).
    pub(crate) fn follow_lanes(&mut self, beats: f64) {
        let Some(host) = self.host.as_mut() else {
            return;
        };
        if self.volume_lane.is_none() && self.pitch_lane.is_none() {
            return;
        }
        let mut settings = host.settings();
        if let Some(value) = self.volume_lane.as_ref().and_then(|l| l.value_at(beats)) {
            settings.volume_db = volume_from_lane(value);
        }
        if let Some(value) = self.pitch_lane.as_ref().and_then(|l| l.value_at(beats)) {
            settings.pitch = pitch_from_lane(value);
        }
        host.set(settings);
    }

    /// The MIDI it hears is rewritten (adapted, transposed or tuned), so it never hands its own
    /// MIDI output on in place.
    fn rewrites_midi(&self) -> bool {
        self.mpe.is_some() || self.host.is_some() || self.tuning.is_some()
    }

    /// Takes over what the same instrument knew in the plan this one replaces.
    pub(crate) fn carry_from(&mut self, old: &Self) {
        if let (Some(mpe), Some(old)) = (self.mpe.as_mut(), old.mpe.as_ref()) {
            mpe.carry_from(old);
        }
        if let (Some(host), Some(old)) = (self.host.as_mut(), old.host.as_ref()) {
            host.carry_from(old);
        }
        tuning::carry(&mut self.tuning, old.tuning.as_deref());
        // A pass in progress goes on (the writers are plain state; the lanes are the new
        // plan's own copy of the project's).
        if self.writes_at == old.writes_at {
            self.volume_writer = old.volume_writer;
            self.pitch_writer = old.pitch_writer;
        }
    }
}

impl InsertSlot {
    /// The slot's row in the meter bank: its id and the channels of its key input bus.
    fn meter_entry(&self) -> (InsertId, Option<u32>) {
        (self.id, (self.aux_inputs > 0).then_some(self.key_channels))
    }

    /// Takes over the delayed dry signal of the slot's predecessor in the plan it replaces,
    /// so a plan swap does not cut it.
    fn adopt_dry(&mut self, old: &mut Self) {
        if let (Some(dry), Some(old_dry)) = (self.dry.as_mut(), old.dry.as_mut()) {
            dry.adopt(old_dry);
        }
        if let (Some(fallback), Some(old_fallback)) =
            (self.fallback.as_mut(), old.fallback.as_mut())
        {
            fallback.adopt(old_fallback);
        }
        if let (Some(auto), Some(old_auto)) = (self.auto.as_mut(), old.auto.as_ref()) {
            auto.adopt(old_auto);
        }
        // What the track's MIDI stream announced so far stays known.
        if let (Some(filter), Some(old_filter)) =
            (self.midi_filter.as_mut(), old.midi_filter.as_ref())
        {
            filter.adopt(old_filter);
        }
        // The delayed key goes on too, so a plan swap does not cut it.
        if let (Some(delay), Some(old_delay)) = (self.key_delay.as_mut(), old.key_delay.as_mut()) {
            delay.line.adopt(&mut old_delay.line);
        }
    }
}

/// Keeps a failing insert from clicking: when it returns
/// [`ProcessStatus::Error`](hyperion_core::ProcessStatus::Error) (a crashed plug-in, a missed
/// sandbox deadline) its output is silence, so the track's signal after it would jump. The
/// failed block instead ramps from the insert's last output sample to zero, and its first good
/// block afterwards fades in, both over [`INSERT_FADE_FRAMES`] frames.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct InsertGuard {
    pub(crate) failed: bool,
    pub(crate) last: [f32; 2],
    /// The insert returned [`ProcessStatus::Error`](hyperion_core::ProcessStatus::Error) in its
    /// last block (`failed` is also set by a reset, to fade the next block in).
    pub(crate) faulted: bool,
}

/// The most latency of one insert that is compensated, in frames (87 seconds at 48 kHz); a
/// plug-in that reports more is taken at this value.
pub const MAX_INSERT_LATENCY: u32 = 1 << 22;

/// Length of the fades around a failing insert, in frames.
pub const INSERT_FADE_FRAMES: usize = 96;

impl Drop for InsertSlot {
    fn drop(&mut self) {
        // Plans are dropped off the audio thread (they return as garbage), so this is where
        // processors that left the session retire: a lent instance goes back to the
        // application as it is, an engine-made one is released and dropped (or parks while
        // its track is deactivated).
        match (self.processor.take(), self.home.as_ref()) {
            (Some(processor), Some(home)) => home.give_back(processor),
            (Some(processor), None) => {
                ParkedInserts::retire(self.parked.as_deref(), self.id, processor);
            }
            (None, _) => {}
        }
    }
}

/// An audio clip ready to play.
pub(crate) struct ScheduledClip {
    pub(crate) playback: ClipPlayback,
    pub(crate) reader: Box<dyn ClipReader>,
    /// Where the reader came from: a plan swap hands a running reader of the same source to
    /// the new plan (streaming readers keep their prefetch position).
    pub(crate) source: Arc<dyn ClipSource>,
    /// The reader was handed to a newer plan (set on the old plan).
    pub(crate) carried: bool,
    /// Sampler modulation (envelope, LFO, filter), when the clip has any switched on.
    pub(crate) modulation: Option<ClipModulationRt>,
    /// Gain and pan envelopes, when the clip has any.
    pub(crate) envelopes: Option<ClipEnvelopesRt>,
    /// Pitch envelope, when the clip has one.
    pub(crate) pitch: Option<ClipPitchWarp>,
    pub(crate) mod_state: ClipModState,
    /// Index of the clip in the track description's audio clips.
    pub(crate) index: usize,
    /// The clip's own effect chain.
    pub(crate) chain: Option<ClipChainRt>,
    /// Start beat of a stretched clip whose speed follows the tempo: under a tempo map its
    /// reader is re-timed for every segment ([`ClipReader::follow_tempo`]). `None` otherwise.
    pub(crate) tempo_follow: Option<f64>,
}

/// An audio clip's effect chain, ready to run.
pub(crate) struct ClipChainRt {
    pub(crate) slots: Vec<InsertSlot>,
    pub(crate) mix: f32,
    pub(crate) input_gain: f32,
    pub(crate) output_gain: f32,
    /// The clip's audio on its way through the chain.
    pub(crate) wet: AudioBuffer,
    /// The clip's audio before the chain (used when `mix` is below 1).
    pub(crate) dry: AudioBuffer,
    /// Holds the dry signal back by the chain's latency, so it meets the chain's output at
    /// the same sample; `None` for a chain without latency or without a dry share.
    pub(crate) dry_delay: Option<DelayLine>,
    /// `dry_delay` goes on from the previous plan's chain.
    dry_taken: bool,
    /// The parameter events of the slot that runs, from its automation lanes (room for every
    /// lane's events in a block; empty when no slot is automated).
    pub(crate) params: EventBuffer,
}

impl ClipChainRt {
    /// A chain of `slots` with its mix and gains (limited like the legacy chain's), buffers
    /// for `max` frames and room for the parameter events of its automated slots.
    pub(crate) fn new(
        slots: Vec<InsertSlot>,
        mix: f32,
        input_gain: f32,
        output_gain: f32,
        max: usize,
    ) -> Self {
        let lanes = slots.iter().map(|s| s.param_lanes.len()).max().unwrap_or(0);
        let grid = usize::try_from(PARAM_EVENT_GRID).unwrap_or(1).max(1);
        Self {
            dry_delay: chain_dry_delay(&slots, mix),
            dry_taken: false,
            slots,
            mix: chain_level(mix, 1.0),
            input_gain: chain_level(input_gain, 8.0),
            output_gain: chain_level(output_gain, 8.0),
            wet: AudioBuffer::new(2, max),
            dry: AudioBuffer::new(2, max),
            params: EventBuffer::with_capacity(lanes * (max / grid + 2)),
        }
    }

    /// A slot has no processor yet: it runs in the previous plan.
    fn waits(&self) -> bool {
        self.slots.iter().any(|s| s.processor.is_none())
    }
}

/// The dry delay of a chain with these slots and this mix: the latency of its active slots
/// when the chain blends, `None` otherwise.
fn chain_dry_delay(slots: &[InsertSlot], mix: f32) -> Option<DelayLine> {
    let latency = slots
        .iter()
        .filter(|s| !s.bypass)
        .fold(0u32, |sum, s| sum.saturating_add(s.latency));
    (chain_level(mix, 1.0) < FULLY_WET && latency > 0)
        .then(|| DelayLine::new(2, usize::try_from(latency).unwrap_or(0)))
}

/// The levels of a track's whole insert chain in a plan ([`ChainLevels`]); `None` on a track
/// at unity. As in 1.x: input gain, the inserts, output gain, then the
/// chain mix against the signal that entered the chain, held back by the chain's latency.
pub(crate) struct TrackChainRt {
    input_gain: f32,
    output_gain: f32,
    mix: f32,
    /// The signal in front of the chain (after the input gain), for the mix.
    dry: AudioBuffer,
    /// Holds the dry copy back by the latency of the chain's inserts.
    delay: Option<DelayLine>,
}

impl TrackChainRt {
    /// The chain levels of a track whose inserts are `inserts`, `None` at unity. Allocates.
    fn new(levels: ChainLevels, inserts: &[InsertSlot], max_frames: usize) -> Option<Self> {
        let input_gain = chain_level(levels.input_gain, 8.0);
        let output_gain = chain_level(levels.output_gain, 8.0);
        let mix = chain_level(levels.mix, 1.0);
        let blend = mix < FULLY_WET;
        if is_unity(input_gain) && is_unity(output_gain) && !blend {
            return None;
        }
        let latency = inserts
            .iter()
            .filter(|s| !s.bypass)
            .fold(0u32, |sum, s| sum.saturating_add(s.latency));
        Some(Self {
            input_gain,
            output_gain,
            mix,
            dry: AudioBuffer::new(if blend { 2 } else { 0 }, max_frames),
            delay: (blend && latency > 0)
                .then(|| DelayLine::new(2, usize::try_from(latency).unwrap_or(0))),
        })
    }

    /// In front of the first insert: the input gain, then the dry copy. Real-time safe.
    pub(crate) fn before(&mut self, main: &mut AudioViewMut<'_>, locate: bool) {
        let frames = main.frames();
        if !is_unity(self.input_gain) {
            for ch in 0..main.num_channels() {
                for s in main.channel_mut(ch).iter_mut() {
                    *s *= self.input_gain;
                }
            }
        }
        if self.mix < FULLY_WET {
            let n = frames.min(self.dry.capacity());
            self.dry.set_frames(n);
            for ch in 0..self.dry.num_channels() {
                let source = ch.min(main.num_channels().saturating_sub(1));
                if main.num_channels() == 0 {
                    self.dry.channel_mut(ch).fill(0.0);
                } else {
                    self.dry.channel_mut(ch)[..n].copy_from_slice(&main.channel(source)[..n]);
                }
            }
            if let Some(delay) = self.delay.as_mut() {
                if locate {
                    delay.reset();
                }
                delay.process(&mut self.dry, 0, n);
            }
        }
    }

    /// Behind the last insert: the output gain and the mix. Real-time safe.
    pub(crate) fn after(&mut self, main: &mut AudioViewMut<'_>) {
        let blend = self.mix < FULLY_WET;
        if !blend && is_unity(self.output_gain) {
            return;
        }
        let (wet_gain, dry_gain) = if blend {
            (self.output_gain * self.mix, 1.0 - self.mix)
        } else {
            (self.output_gain, 0.0)
        };
        let n = if blend {
            main.frames().min(self.dry.frames())
        } else {
            main.frames()
        };
        for ch in 0..main.num_channels() {
            let out = &mut main.channel_mut(ch)[..n];
            if blend {
                let dry = self.dry.channel(ch.min(self.dry.num_channels() - 1));
                for (y, d) in out.iter_mut().zip(&dry[..n]) {
                    *y = *y * wet_gain + *d * dry_gain;
                }
            } else {
                for y in out.iter_mut() {
                    *y *= wet_gain;
                }
            }
        }
    }

    /// Takes the delayed dry signal of the chain's previous plan. Real-time safe.
    fn adopt(&mut self, old: &mut Self) {
        if let (Some(delay), Some(old_delay)) = (self.delay.as_mut(), old.delay.as_mut()) {
            delay.adopt(old_delay);
        }
    }
}

/// A gain close enough to 1 to leave the signal alone.
fn is_unity(gain: f32) -> bool {
    (gain - 1.0).abs() <= 0.001
}

/// A track's MIDI FX chain in a plan: the processor (`None` until a plan swap moves the
/// running one in) and where it returns to.
pub(crate) struct MidiFxRt {
    pub(crate) processor: Option<Box<MidiFxProcessor>>,
    pub(crate) home: MidiFxInstance,
}

impl Drop for MidiFxRt {
    fn drop(&mut self) {
        // Plans are dropped off the audio thread (they return as garbage).
        if let Some(processor) = self.processor.take() {
            self.home.give_back(processor);
        }
    }
}

/// The effect chain of a MIDI clip: it processes the instrument's output on the track.
pub(crate) struct MidiClipChainRt {
    /// Index of the clip in the track description's MIDI clips.
    pub(crate) clip: usize,
    /// First timeline sample of the clip.
    pub(crate) start: i64,
    /// One past the clip's last timeline sample.
    pub(crate) end: i64,
    pub(crate) chain: ClipChainRt,
}

/// Takes `slot` out of the signal path or puts it back ([`TrackChange::InsertSuspend`],
/// [`TrackChange::ClipInsertSuspend`]). Called between blocks, so no `process` call of the
/// slot is under way. Real-time safe.
fn suspend_slot(slot: &mut InsertSlot, suspended: bool, meters: &MeterBank) {
    let resumed = slot.suspended && !suspended;
    if resumed {
        // Back in the path: an instrument's first block fades in from silence; an effect's
        // cross-fades from the signal that passed it by (`process`).
        slot.guard.failed = true;
    }
    slot.suspend_fade = (suspended && !slot.suspended) || resumed;
    slot.suspended = suspended;
    meters.set_insert_suspended(slot.status, suspended);
}

/// The slot `insert` of the effect chain of the track's audio clip `clip` (MIDI clip with
/// `midi`), if the plan runs that chain. Real-time safe.
fn clip_chain_slot(
    track: &mut TrackNode,
    midi: bool,
    clip: usize,
    insert: InsertId,
) -> Option<&mut InsertSlot> {
    let chain = if midi {
        track
            .midi_chains
            .iter_mut()
            .find(|c| c.clip == clip)
            .map(|c| &mut c.chain)
    } else {
        track
            .clips
            .iter_mut()
            .find(|c| c.index == clip && c.chain.is_some())
            .and_then(|c| c.chain.as_mut())
    }?;
    chain.slots.iter_mut().find(|s| s.id == insert)
}

/// Limits a chain level: non-finite values count as 1.
fn chain_level(value: f32, max: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, max)
    } else {
        1.0
    }
}

/// An insert that could not run in a plan: its processor refused the configuration. The plan
/// keeps the slot, switched off and silent, so the rest of the session plays (see
/// [`SessionPlan::skipped_inserts`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedInsert {
    /// The track whose insert, lane instrument or chain holds it.
    pub track: TrackId,
    /// The insert.
    pub insert: InsertId,
    /// Why it does not run.
    pub reason: String,
}

/// Stands in for an insert that could not run: does nothing (the slot is bypassed; a lane
/// host clears its buffer before it renders, so a lane instrument stays silent).
pub(crate) struct Inert;

impl Processor for Inert {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, _ctx: &mut hyperion_core::ProcessContext<'_, '_>) -> ProcessStatus {
        ProcessStatus::Continue
    }
}

/// Creates (`create`) and prepares the processor of a new insert. `Err(Some(reason))`: the
/// processor refused the configuration (a lent instance has gone back to `home`); the insert
/// is skipped. `Err(None)`: `create` found no instance (a lent one that is not in its handle,
/// still in another plan): the caller's bug, the compile fails.
fn new_processor(
    create: impl FnOnce() -> Option<Box<dyn Processor>>,
    home: Option<&crate::session::InsertInstance>,
    info: &PrepareInfo,
) -> Result<Box<dyn Processor>, Option<String>> {
    let mut processor = create().ok_or(None)?;
    match processor.prepare(info) {
        Ok(()) => Ok(processor),
        Err(error) => {
            // A lent instance goes back to the application, not down with the plan.
            if let Some(home) = home {
                home.give_back(processor);
            }
            Err(Some(format!("it failed to prepare: {error}")))
        }
    }
}

/// Creates and prepares the processor of a clip chain insert, or leaves the slot empty when
/// the insert already runs in the engine (it arrives with the plan swap). Returns the slot,
/// the processor's tail (`known_tail` for a running one) and, for an insert whose processor
/// refused the configuration, why (its slot is then switched off and silent). The slot's
/// latency is what the processor reports (`known_latency` for a running one).
#[allow(clippy::too_many_arguments, reason = "the compile context of one slot")]
fn chain_slot(
    insert: &crate::session::InsertDesc,
    live: &BTreeSet<InsertId>,
    parked: &Arc<ParkedInserts>,
    known_tail: Tail,
    known_latency: u32,
    config: &PlanConfig,
    status: usize,
    lanes_play: bool,
    slot_lanes: Option<&crate::session::InsertSlotLanesDesc>,
) -> Result<(InsertSlot, Tail, Option<String>), CompileError> {
    let mut home = match &insert.source {
        InsertSource::Instance(instance) => Some(instance.clone()),
        InsertSource::Factory(_) => None,
    };
    let mut failed = None;
    let (processor, tail, latency) = if live.contains(&insert.id) {
        (None, known_tail, known_latency)
    } else {
        let created = new_processor(
            || match &insert.source {
                InsertSource::Factory(factory) => parked.lend(insert.id, || factory()),
                InsertSource::Instance(instance) => instance.take(),
            },
            home.as_ref(),
            &PrepareInfo {
                sample_rate: config.sample_rate,
                max_block_frames: config.max_block_frames.max(1),
                mode: config.mode,
                layout: insert.layout.clone(),
            },
        );
        match created {
            Ok(p) => {
                let tail = p.tail();
                let latency = bounded_latency(p.latency_frames());
                (Some(p), tail, latency)
            }
            Err(None) => return Err(CompileError::InstanceMissing(insert.id)),
            Err(Some(reason)) => {
                failed = Some(reason);
                home = None;
                let inert: Box<dyn Processor> = Box::new(Inert);
                (Some(inert), Tail::None, 0)
            }
        }
    };
    // Automated slot mix and switch (read only: a clip chain is never written).
    let auto = failed
        .is_none()
        .then(|| {
            SlotAutomation::new(
                slot_lanes.filter(|_| lanes_play),
                !insert.bypass,
                true,
                None,
            )
        })
        .flatten();
    // A switch lane keeps the slot in the chain, with its latency: the lane can switch it on.
    let bypass = failed.is_some()
        || (insert.bypass && !auto.as_ref().is_some_and(SlotAutomation::has_switch));
    let auto = auto.filter(|_| !bypass);
    // The slot's own wet/dry mix: a dry copy of what enters the slot, held back by the
    // slot's latency. A fully wet slot (the default) has none; an automated slot always has
    // one (the lanes move the mix, and a switched-off slot passes the delayed dry signal).
    let mix = sanitize_mix(insert.mix);
    let dry = (failed.is_none() && (auto.is_some() || mix < FULLY_WET)).then(|| {
        DryMix::new(
            2,
            usize::try_from(config.max_block_frames.max(1)).unwrap_or(1),
            usize::try_from(latency).unwrap_or(0),
        )
    });
    // A failing slot falls back to its delayed input (the dry path does that when there is
    // one).
    let fallback = (!bypass && dry.is_none()).then(|| {
        DryMix::new(
            2,
            usize::try_from(config.max_block_frames.max(1)).unwrap_or(1),
            usize::try_from(latency).unwrap_or(0),
        )
    });
    Ok((
        InsertSlot {
            id: insert.id,
            processor,
            bypass,
            aux_inputs: 0,
            key_bus: 0,
            key_channels: 0,
            // A clip chain's slot reads its lanes (legacy clip automation); it is never
            // written.
            param_lanes: insert
                .param_lanes
                .iter()
                .filter(|l| lanes_play && !l.lane.is_empty())
                .map(|l| ParamLane {
                    param: l.param,
                    lane: l.lane.clone(),
                    last: None,
                    writer: LaneWriter::new(),
                    key: None,
                    steps: l.lane.steps(),
                })
                .collect(),
            latency,
            parked: (home.is_none() && failed.is_none()).then(|| Arc::clone(parked)),
            home,
            status,
            reset: false,
            suspended: false,
            suspend_fade: false,
            guard: InsertGuard::default(),
            levels: None,
            mix,
            dry,
            fallback,
            auto,
            midi_filter: None,
            passes_midi: false,
            sends_port: false,
            idle: IdleSkip::NEVER,
            tail,
            quiet_blocks: 0,
            asleep: false,
            ring: crate::session::IdleRing::default(),
            instrument: None,
            tuning: None,
            key: None,
            key_fold: None,
            key_delay: None,
        },
        tail,
        failed,
    ))
}

/// The volume gate of a strip that stays goes on in the new plan; the strip's first one glides
/// in, and one that was removed glides out first (the old gate moves over; nothing is allocated
/// or freed). Real-time safe.
fn adopt_volume_gate(new: &mut Option<Box<VolumeGateRt>>, old: &mut Option<Box<VolumeGateRt>>) {
    match (new.as_mut(), old.as_ref()) {
        (Some(gate), Some(old_gate)) => gate.adopt(old_gate),
        (Some(gate), None) => gate.glide_in(),
        (None, Some(old_gate)) if !old_gate.idle() => {
            core::mem::swap(new, old);
            if let Some(gate) = new.as_mut() {
                gate.release();
            }
        }
        (None, _) => {}
    }
}

/// Moves running clip readers of `old` to the matching clips of `new` (same source, at the same
/// index or one index away, so the check stays O(clips)). Real-time safe.
fn carry_readers(new: &mut [ScheduledClip], old: &mut [ScheduledClip]) {
    for (i, clip) in new.iter_mut().enumerate() {
        for j in [Some(i), i.checked_sub(1), i.checked_add(1)]
            .into_iter()
            .flatten()
        {
            if let Some(previous) = old.get_mut(j)
                && !previous.carried
                && Arc::ptr_eq(&previous.source, &clip.source)
            {
                core::mem::swap(&mut clip.reader, &mut previous.reader);
                // The running reader plays on with the new plan's pitch envelope (pointer
                // swap; the old one leaves with the old plan).
                if let (Some(new_pitch), Some(old_pitch)) = (
                    clip.reader.pitch_envelope_slot(),
                    previous.reader.pitch_envelope_slot(),
                ) {
                    core::mem::swap(new_pitch, old_pitch);
                }
                // The filter memory of the running clip goes along, so a swap does not click.
                clip.mod_state = previous.mod_state;
                previous.carried = true;
                break;
            }
        }
    }
}

/// Event port that marks live input inside a track's event list while an MPE adaptation runs
/// on any of its inserts (it is 0 again when the events reach an insert).
pub(crate) const LIVE_EVENT_PORT: u16 = u16::MAX;

/// MPE adaptation state of one instrument track.
pub(crate) struct MpeSlotRt {
    pub(crate) desc: crate::session::MpeSlotDesc,
    pub(crate) chain: ChainMpeState,
    pub(crate) translator: SlotMpeTranslator,
    /// Native per-note tuning ([`MpeSlotDesc::native_tuning`](crate::session::MpeSlotDesc)).
    pub(crate) tuner: NoteTuner,
    /// The instrument's MPE switch was turned on.
    pub(crate) switch_on: bool,
}

impl MpeSlotRt {
    pub(crate) fn new(desc: crate::session::MpeSlotDesc) -> Self {
        Self {
            desc,
            chain: ChainMpeState::new(),
            translator: SlotMpeTranslator::new(),
            tuner: NoteTuner::new(),
            switch_on: false,
        }
    }

    /// Takes over what the stream announced and the switch state of the plan this one
    /// replaces.
    pub(crate) fn carry_from(&mut self, old: &Self) {
        self.chain = old.chain;
        self.translator = old.translator;
        self.tuner = old.tuner;
        self.switch_on = old.switch_on;
    }

    /// Writes into `out` (emptied first) what the instrument hears of `events` (the stream
    /// [`chain`](Self::chain) has already tracked, through the insert's channel): the MPE
    /// switch turned on with the first member note, then the events as they are for an
    /// instrument that hears the bend range messages, else adapted to its bend handling.
    /// Live events are marked by [`LIVE_EVENT_PORT`] (a player's wheel is never rescaled);
    /// every event written has port 0. Real-time safe.
    pub(crate) fn adapt(&mut self, events: &[Event], out: &mut EventBuffer) {
        let arrived = self.translator.member_note_arrived(&self.chain, events);
        out.clear();
        if arrived && let Some(id) = self.desc.mpe_switch {
            // The instrument's own MPE mode goes on with the first member note.
            self.switch_on = true;
            let _ = out.push(Event::new(0, EventBody::Param { id, value: 1.0 }));
        }
        if self.desc.native_tuning {
            self.tuner.tune(
                &self.chain,
                events,
                |index| events.get(index).is_some_and(|e| e.port == LIVE_EVENT_PORT),
                &mut |event| {
                    let _ = out.push(Event { port: 0, ..event });
                },
            );
        } else if self.desc.hears_rpn {
            for event in events {
                let _ = out.push(Event { port: 0, ..*event });
            }
        } else {
            self.translator.translate(
                &self.chain,
                self.desc.per_note || self.switch_on,
                self.desc.bend_range_semitones,
                events,
                |index| events.get(index).is_some_and(|e| e.port == LIVE_EVENT_PORT),
                &mut |event| {
                    let _ = out.push(Event { port: 0, ..event });
                },
            );
        }
    }
}

/// Live MIDI events one instrument track takes per segment.
pub(crate) const LIVE_EVENT_CAPACITY: usize = 256;

/// Compiled track: what to do (shape and parameters).
pub(crate) struct TrackNode {
    pub(crate) id: TrackId,
    pub(crate) kind: TrackKind,
    /// Position in the plan's track list (meter slot).
    pub(crate) index: usize,
    pub(crate) volume: f32,
    /// Resolved VCA gain (linear).
    pub(crate) vca_gain: f32,
    /// Volume lanes of the automated VCAs up the chain ([`TrackDesc::vca_lanes`], empty
    /// ones left out).
    pub(crate) vca_lanes: Vec<AutomationLane>,
    pub(crate) pan: f32,
    pub(crate) mute: bool,
    pub(crate) solo: bool,
    /// Not silenced by another track's solo.
    pub(crate) solo_safe: bool,
    /// Detached from the master ([`TrackDesc::no_output`]).
    pub(crate) no_output: bool,
    /// The gain left to it by another track's solo ([`TrackDesc::solo_dim`]; 0: silence).
    pub(crate) solo_dim: f32,
    /// MIDI offset in frames ([`midi_offset_frames`]): the MIDI clips play this much later.
    pub(crate) midi_offset: i64,
    /// Compensation taken on the track itself instead of at the sum
    /// ([`TrackDesc::external_midi`](crate::session::TrackDesc::external_midi)), in frames:
    /// added to [`Self::offset_in`].
    pub(crate) hardware_delay: i64,
    /// Outboard latency of the track, in frames: the cue mixes line the other
    /// tracks' cue sends up with it, as the sum does.
    pub(crate) hardware_latency: u32,
    pub(crate) mono: bool,
    pub(crate) volume_lane: Option<AutomationLane>,
    pub(crate) pan_lane: Option<AutomationLane>,
    pub(crate) inserts: Vec<InsertSlot>,
    /// Cross-track MIDI ([`TrackDesc::midi_target`]): the 0-based channel this track sends
    /// its stream on to another track; its own inserts then hear none.
    pub(crate) midi_send: Option<u8>,
    /// The tracks whose MIDI joins this track's stream (in session order), with the insert
    /// that sends it when it is one insert's output ([`TrackDesc::midi_port`]).
    pub(crate) midi_from: Vec<(TrackId, Option<InsertId>)>,
    /// The chain's input gain, output gain and mix ([`TrackChainRt`]).
    pub(crate) chain_levels: Option<TrackChainRt>,
    /// The console stages ([`ConsoleRt`]); `None` without them.
    pub(crate) console: Option<Box<ConsoleRt>>,
    /// The volume gate behind the console ([`VolumeGateRt`]); `None` without one.
    pub(crate) volume_gate: Option<Box<VolumeGateRt>>,
    /// The master bus stage ([`MasterStageRt`]); `None` on every other track and on a master
    /// without one.
    pub(crate) master_stage: Option<Box<MasterStageRt>>,
    pub(crate) clips: Vec<ScheduledClip>,
    pub(crate) midi: Option<CompiledMidiClips>,
    /// The MIDI FX chain in front of the first insert.
    pub(crate) midi_fx: Option<MidiFxRt>,
    /// Effect chains of MIDI clips in clip order.
    pub(crate) midi_chains: Vec<MidiClipChainRt>,
    /// How long the chain of an ended clip (MIDI or audio) keeps running, in frames.
    pub(crate) midi_chain_tail: i64,
    /// Pattern clips sorted by start (empty without a pattern set).
    pub(crate) pattern_clips: Vec<PatternClipRef>,
    /// Instruments of plug-in lanes, run by the pattern player.
    pub(crate) lane_hosts: Vec<LaneHost>,
    /// Insert chains of pattern mixer channels, run by the pattern player's mixer.
    pub(crate) pattern_chains: Vec<PatternChainHost>,
    /// Console stages of pattern mixer channels, run by the pattern player's mixer.
    pub(crate) pattern_consoles: Vec<PatternConsoleHost>,
    /// Pattern mode plays the active pattern here ([`SessionDesc::pattern_target`]).
    pub(crate) plays_pattern: bool,
    /// Auxiliary outputs of the track's instrument (the first insert) that other tracks tap.
    pub(crate) aux_out: Option<AuxOut>,
    /// Keys taken from this track ([`SendPoint::Key`]): each gets the block after the chain
    /// and the console, before mute and solo. Non-empty: the track plays while not heard.
    pub(crate) key_out: Vec<TapCell>,
    /// The device input the track monitors.
    pub(crate) input_monitor: Option<crate::session::InputMonitor>,
    /// Automation of the instrument's host volume and pitch (lane encoding).
    pub(crate) host_volume_lane: Option<AutomationLane>,
    pub(crate) host_pitch_lane: Option<AutomationLane>,
    /// Track pitch bend and vibrato lanes ([`TrackDesc::track_pitch`]); `None` while the
    /// automation mode is Off or no lane has points (the stage, if any, glides to neutral).
    pub(crate) pitch_lanes: Option<Box<TrackPitchLanes>>,
    /// A route taps this track before its fader, or it is the freeze target.
    pub(crate) pre_tap: bool,
    /// Latency of the signal arriving at the track's inputs, in frames (plug-in delay
    /// compensation): the track reads its timeline that much earlier.
    pub(crate) offset_in: i64,
    /// A stem or freeze render is active: solo is ignored.
    pub(crate) ignore_solo: bool,
    /// Freeze target: its mute is ignored.
    pub(crate) forced: bool,
    /// A deactivated track's stand-in ([`TrackDesc::deactivated`]): silent whatever mute,
    /// solo or render arrives.
    pub(crate) deactivated: bool,
}

/// Runtime state of a track: scratch and everything that must stay continuous across plan swaps.
pub(crate) struct TrackState {
    pub(crate) events: EventBuffer,
    /// MIDI plus parameter events of one insert (merged, sorted).
    pub(crate) insert_events: EventBuffer,
    /// The track's MIDI as every insert behind the first one hears it, before the first
    /// one's channel filter and MPE adaptation (no capacity on a track with one insert).
    pub(crate) chain_events: EventBuffer,
    /// What one of those inserts hears through its own channel filter (and, for a later
    /// instrument, its MPE adaptation and host pitch).
    pub(crate) slot_events: EventBuffer,
    /// Scratch of a later instrument's MPE adaptation and host pitch (no capacity without one).
    pub(crate) slot_scratch: EventBuffer,
    /// Live events are marked with [`LIVE_EVENT_PORT`]: an insert of the track adapts MPE.
    pub(crate) marks_live: bool,
    pub(crate) events_out: EventBuffer,
    pub(crate) fader: StereoFader,
    /// The VCA gain, smoothed like the fader.
    pub(crate) vca: LinearSmoother,
    /// What dim-solo leaves of the track (1 while nothing dims it), smoothed like the fader.
    /// Its first block jumps, so a render starts dimmed as playback goes on dimmed.
    pub(crate) dim: LinearSmoother,
    pub(crate) meter: StereoPeakMeter,
    /// The pre-fader peak ([`MeterBank::pre_fader_level`]).
    pub(crate) pre_fader_meter: StereoPeakMeter,
    /// Post-fader RMS, left and right ([`MeterBank::rms`]).
    pub(crate) rms: [RmsMeter; 2],
    /// Post-fader VU, left and right ([`MeterBank::vu`]).
    pub(crate) vu: [RmsMeter; 2],
    /// Post-fader short-term loudness ([`MeterBank::short_term_lufs`]), fed only while read.
    pub(crate) short_term: ShortTermLoudness,
    /// Frames the short-term meter keeps measuring after the last read (0: idle).
    pub(crate) short_term_listen: u64,
    /// Frames the sample tap keeps writing after the last read (0: idle).
    pub(crate) tap_listen: u64,
    pub(crate) volume_cursor: LaneCursor,
    pub(crate) pan_cursor: LaneCursor,
    /// One cursor per entry of [`TrackNode::vca_lanes`].
    pub(crate) vca_cursors: Vec<LaneCursor>,
    pub(crate) player: MidiClipPlayer,
    /// "All notes off" goes in front of the next segment's events
    /// ([`TrackChange::AllNotesOff`]).
    pub(crate) notes_off: bool,
    /// Notes the track's chain holds (what its first insert hears before its channel
    /// filter); released by [`TrackChange::AllNotesOff`].
    pub(crate) held: held_notes::HeldNotes,
    /// The notes this track's MIDI output port ([`TrackDesc::midi_port`]) holds on its target.
    pub(crate) port_held: held_notes::HeldNotes,
    /// Pattern voices and held plug-in lane notes (only on tracks with pattern clips).
    pub(crate) pattern: Option<Box<PatternPlayer>>,
    /// The patterns that render in graph nodes of their own in front of the track.
    pub(crate) parts: Vec<PatternPart>,
    /// One of them already reset the pattern chains for the locate of this segment.
    pub(crate) patterns_located: bool,
    /// The pattern set those clips play (the plan holds one more reference, so replacing
    /// this one never frees the set on the audio thread).
    pub(crate) patterns: Option<Arc<PatternSetSnapshot>>,
    /// Plug-in lane MIDI of the pattern clips, merged into `events`.
    pub(crate) pattern_events: EventBuffer,
    /// Live MIDI input of the current segment (instrument tracks), merged into `events`.
    pub(crate) live: EventBuffer,
    /// MPE adaptation for the track's instrument.
    pub(crate) mpe: Option<MpeSlotRt>,
    /// MIDI input channel of the insert that receives the track's MIDI (the first one).
    pub(crate) midi_filter: Option<midi_filter::MidiChannelFilter>,
    /// MIDI controllers that move parameters of the track's inserts.
    pub(crate) remote: Option<remote::RemoteControl>,
    /// Host volume and pitch of the track's instrument.
    pub(crate) instrument_host: Option<InstrumentHostRt>,
    /// The scale of the track's instrument ([`TrackDesc::tunings`]).
    pub(crate) tuning: Option<Box<tuning::TuningRt>>,
    /// The track's sends into the cue mixes (rendered every segment).
    pub(crate) cue: Vec<CueSendRt>,
    /// The monitored device input of the next segment and how many of its frames are set.
    pub(crate) monitor: AudioBuffer,
    pub(crate) monitor_frames: usize,
    /// Clip renderer scratch (tracks run concurrently, so each has its own).
    pub(crate) renderer: ClipRenderer,
    /// Beat position of every frame (tracks with fader automation only, like the two below).
    pub(crate) beats: Vec<f64>,
    pub(crate) volume_values: Vec<f32>,
    pub(crate) pan_values: Vec<f32>,
    /// Automation writing of the fader and pan lane (tracks whose mode writes).
    pub(crate) lane_write: Option<lane_write::LaneWriteRt>,
    /// The track's modulated fader and what it publishes to the modulation sources.
    pub(crate) modulation: Option<modulate::TrackMod>,
    /// The track pitch stage (tracks with track pitch lanes only).
    pub(crate) track_pitch: Option<Box<TrackPitchRt>>,
}

/// One compiled track: shared by its graph node (processing) and the plan (edits).
pub(crate) struct TrackUnit {
    pub(crate) node: TrackNode,
    pub(crate) state: TrackState,
}

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// A compiled session, ready for the audio thread. See the [module docs](self).
pub struct SessionPlan {
    generation: u64,
    config: PlanConfig,
    pub(crate) tempo: Box<TempoMap>,
    /// The tracks in session order, shared with their graph nodes.
    units: Vec<Arc<ExclusiveCell<TrackUnit>>>,
    ids: Vec<TrackId>,
    kinds: Vec<TrackKind>,
    /// Tracks without an output ([`TrackDesc::no_output`]).
    no_output: Vec<bool>,
    /// Solo switches of the source tracks (to recompute "any solo" without visiting them).
    solos: Vec<bool>,
    order: Vec<usize>,
    /// The track every graph node belongs to: the tracks themselves, then the nodes of the
    /// [`CrossPlan`]; and the links between a pattern's node, its track and its channel taps.
    owners: Vec<usize>,
    links: Vec<(usize, usize)>,
    master: Option<usize>,
    /// `(id, index)` sorted by id, for lookups without allocation.
    lookup: Vec<(TrackId, usize)>,
    /// Tracks whose live MIDI inbox holds events (capacity: one entry per track).
    live_touched: Vec<usize>,
    /// Live MIDI events that found their track's inbox full, since the engine last asked.
    live_overflow: u64,
    /// Tracks that monitor a device input: (index, left channel, right channel).
    monitors: Vec<(usize, u16, Option<u16>)>,
    shared: Arc<PlanShared>,
    /// The pattern set the pattern clips play (the tracks that play one hold a reference each).
    patterns: Option<Arc<PatternSetSnapshot>>,
    meters: Arc<MeterBank>,
    /// Runs the graph (`None`: the plan renders silence).
    exec: Option<Executor>,
    graph: Option<PlanGraph>,
    /// The cue mixes and the tracks that send into them.
    cue: CueBus,
    cue_tracks: Vec<usize>,
    /// Tracks that write automation: their logged steps are collected after the graph ran.
    write_tracks: Vec<usize>,
    /// RMS and VU integrators of the pattern mixer channels (folded after the graph ran).
    pattern_meters: PatternMeters,
    /// The modulation sources and the tracks they move or listen to.
    modulation: Option<modulate::PlanModulation>,
    mod_tracks: Vec<usize>,
    /// Frames of the modulation grid cell run so far (0: no cell open). A device block that
    /// ends inside a cell leaves it open: the next piece keeps the cell's values and what the
    /// tracks note is published once, for the whole cell.
    mod_cell: usize,
    /// A render target taps a track before the master.
    tapped: bool,
    latency: u32,
    /// See [`SessionPlan::master_input_latency`].
    master_input_latency: u32,
    /// Route nodes of automated sends and the latency cell each reads its lane by.
    send_offsets: Vec<(hyperion_graph::NodeId, Arc<AtomicI64>)>,
    tail: Tail,
    /// Inserts that could not run (see [`SessionPlan::skipped_inserts`]).
    skipped: Vec<SkippedInsert>,
    /// Editor wake flags of the plug-in lane instruments; a raised one wakes a resting engine
    /// ([`SessionPlan::editor_woken`]). Their lane host clears them when it runs.
    lane_wakes: Vec<Arc<AtomicBool>>,
    /// Editor wake flags of the tracks' instruments ([`TrackDesc::editor_wakes`]); nothing
    /// else reads them, so the gate clears them.
    track_wakes: Vec<Arc<AtomicBool>>,
    /// Hosted plug-ins' host edit flags ([`SessionDesc::host_edit_wakes`]); the gate clears
    /// them ([`SessionPlan::host_edit_woken`]).
    host_edit_wakes: Vec<Arc<AtomicBool>>,
    /// How the transport follows when this plan brings another tempo ([`TempoFollow`]).
    tempo_follow: TempoFollow,
    /// How an offline render of this plan waits for processors' content
    /// ([`SessionPlan::set_content_wait`]).
    content_wait: crate::render::ContentWait,
}

/// What the transport keeps when a session plan swaps in another tempo map
/// ([`SessionPlan::set_tempo_follow`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TempoFollow {
    /// The playhead, the loop and the punch range keep their beats (a tempo map edit, an undo
    /// of a tempo step, "Keep positions" off).
    #[default]
    Beats,
    /// They keep their time: the playhead its sample, the loop and punch range their samples,
    /// so their beats scale by `new / previous` tempo (a project tempo change with "Keep
    /// positions" on).
    Time,
}

/// What an offline render outputs (see [`SessionPlan::set_render_target`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RenderTarget {
    /// The full mix (master output).
    Master,
    /// A stem (legacy export): for an audio/instrument track, the track alone through its
    /// downstream chain to the master; for a bus/aux/return, the bus post-fader output with
    /// everything feeding it, before master processing.
    Stem(TrackId),
    /// Freeze render: the track's pre-fader signal (after its inserts), mute and solo ignored.
    /// An audio or instrument track is rendered alone: audio that other tracks route into it
    /// is left out, as the legacy freeze did. A bus, aux or return comes with everything
    /// feeding it. In both targets a sidechain key the rendered tracks hear plays as it does
    /// live (a key bus with what feeds it), so the render holds what the key did.
    Freeze(TrackId),
}

/// Why a render target cannot be set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetError {
    /// The track is not in the plan.
    UnknownTrack(TrackId),
    /// The target's graph could not be built (message from `hyperion-graph`).
    Graph(String),
}

impl fmt::Display for TargetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownTrack(id) => {
                write!(f, "render target track {} is not in the session", id.0)
            }
            Self::Graph(message) => write!(f, "render target graph: {message}"),
        }
    }
}

impl std::error::Error for TargetError {}

impl fmt::Debug for SessionPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionPlan")
            .field("generation", &self.generation)
            .field("config", &self.config)
            .field("tracks", &self.ids.len())
            .field("order", &self.order)
            .field("master", &self.master)
            .field("latency", &self.latency)
            .finish_non_exhaustive()
    }
}

/// Everything a plan is assembled from (see [`SessionPlan::from_parts`]).
struct PlanParts {
    config: PlanConfig,
    tempo: Box<TempoMap>,
    units: Vec<TrackUnit>,
    order: Vec<usize>,
    /// The track every graph node belongs to and the links between the nodes
    /// ([`CrossPlan`]).
    owners: Vec<usize>,
    links: Vec<(usize, usize)>,
    master: Option<usize>,
    patterns: Option<Arc<PatternSetSnapshot>>,
    built: Option<BuiltGraph>,
    tail: Tail,
    cue_mixes: Vec<crate::session::CueMixDesc>,
    modulation: Option<modulate::PlanModulation>,
    /// Every insert in meter bank order (an insert's `status`), chain inserts included, with
    /// the channels of its key input bus.
    meter_inserts: Vec<(InsertId, Option<u32>)>,
    /// The automated sends, in the order of the graph's send lanes.
    send_keys: Vec<(TrackId, TrackId)>,
    /// The live sends (source, destination), in the order of the routes' live cells.
    live_sends: Vec<(TrackId, TrackId)>,
}

impl SessionPlan {
    /// Whether an instrument's editor queued events (a pad, an on-screen keyboard) that its
    /// host has not run yet: the engine runs the session even while it rests. Real-time
    /// safe: one relaxed load per flag. A lane flag stays for its lane host to clear when
    /// it runs in this pass; a track flag is cleared here (the track's instrument runs in
    /// every pass the engine makes).
    pub(crate) fn editor_woken(&self) -> bool {
        let lanes = self
            .lane_wakes
            .iter()
            .any(|wake| wake.load(Ordering::Relaxed));
        // Every raised flag is cleared, so no short-circuit.
        let mut tracks = false;
        for wake in &self.track_wakes {
            if wake.load(Ordering::Relaxed) && wake.swap(false, Ordering::Relaxed) {
                tracks = true;
            }
        }
        lanes || tracks
    }

    /// Whether a hosted plug-in has a host parameter edit waiting for a processed block (the
    /// only way to its audio side while it is active): a resting engine runs a short pass.
    /// Real-time safe: one relaxed load per flag, a swap for a raised one; every raised flag is
    /// cleared (no short-circuit).
    pub(crate) fn host_edit_woken(&self) -> bool {
        let mut woken = false;
        for wake in &self.host_edit_wakes {
            if wake.load(Ordering::Relaxed) && wake.swap(false, Ordering::Relaxed) {
                woken = true;
            }
        }
        woken
    }

    /// A plan without tracks: renders silence. Allocates.
    pub fn silent(config: &PlanConfig, tempo: &TempoMap) -> Box<Self> {
        Box::new(Self::from_parts(
            PlanParts {
                config: config.clone(),
                tempo: Box::new(tempo.clone()),
                units: Vec::new(),
                order: Vec::new(),
                owners: Vec::new(),
                links: Vec::new(),
                master: None,
                patterns: None,
                built: None,
                tail: Tail::None,
                cue_mixes: Vec::new(),
                modulation: None,
                meter_inserts: Vec::new(),
                send_keys: Vec::new(),
                live_sends: Vec::new(),
            },
            None,
        ))
    }

    fn from_parts(parts: PlanParts, pool: Option<&(Arc<dyn WorkerPool>, ParallelConfig)>) -> Self {
        let PlanParts {
            config,
            tempo,
            units,
            order,
            owners,
            links,
            master,
            patterns,
            built,
            tail,
            cue_mixes,
            modulation,
            meter_inserts,
            send_keys,
            live_sends,
        } = parts;
        let mod_tracks: Vec<usize> = units
            .iter()
            .enumerate()
            .filter(|(_, u)| u.state.modulation.is_some())
            .map(|(i, _)| i)
            .collect();
        let cue_tracks: Vec<usize> = units
            .iter()
            .enumerate()
            .filter(|(_, u)| !u.state.cue.is_empty())
            .map(|(i, _)| i)
            .collect();
        let cue = CueBus::new(&cue_mixes, config.max_frames(), !cue_tracks.is_empty());
        let ids: Vec<TrackId> = units.iter().map(|u| u.node.id).collect();
        let monitors: Vec<(usize, u16, Option<u16>)> = units
            .iter()
            .enumerate()
            .filter_map(|(i, u)| u.node.input_monitor.map(|m| (i, m.left, m.right)))
            .collect();
        let kinds: Vec<TrackKind> = units.iter().map(|u| u.node.kind).collect();
        let no_output: Vec<bool> = units.iter().map(|u| u.node.no_output).collect();
        let write_tracks: Vec<usize> = units
            .iter()
            .enumerate()
            .filter(|(_, u)| u.state.lane_write.is_some())
            .map(|(i, _)| i)
            .collect();
        let solos: Vec<bool> = units
            .iter()
            .map(|u| u.node.kind.is_source() && u.node.solo)
            .collect();
        let mut lookup: Vec<(TrackId, usize)> =
            ids.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        lookup.sort_unstable();
        let mut bank = MeterBank::new(ids.clone(), meter_inserts).with_sends(send_keys);
        bank.has_master_stage = units.iter().any(|u| u.node.master_stage.is_some());
        let meters = Arc::new(bank);
        let mut shared = PlanShared::new(
            (*tempo).clone(),
            Arc::clone(&meters),
            solos.iter().any(|s| *s),
        )
        .with_live_sends(live_sends);
        if units.iter().any(|u| !u.state.parts.is_empty()) {
            shared = shared.with_heard(units.len());
        }
        let shared = Arc::new(shared);
        let units: Vec<Arc<ExclusiveCell<TrackUnit>>> = units
            .into_iter()
            .map(|unit| Arc::new(ExclusiveCell::new(unit)))
            .collect();

        let mut send_offsets = Vec::new();
        let (exec, graph) = match built {
            None => (None, None),
            Some(built) => {
                let mut nodes = NodeStore::with_capacity(built.graph.slot_count());
                for (index, cell) in units.iter().enumerate() {
                    if let Some(node) = built.graph.node(index) {
                        let processor = TrackProcessor::new(Arc::clone(cell), Arc::clone(&shared));
                        drop(nodes.insert(node, Box::new(processor)));
                    }
                    let parts: Vec<usize> = cell.try_borrow().map_or_else(Vec::new, |unit| {
                        unit.state.parts.iter().map(|part| part.node).collect()
                    });
                    for (part, node) in parts.into_iter().enumerate() {
                        if let Some(node) = built.graph.node(node) {
                            let processor =
                                PartProcessor::new(Arc::clone(cell), part, Arc::clone(&shared));
                            drop(nodes.insert(node, Box::new(processor)));
                        }
                    }
                }
                for (node, processor) in
                    built.pan_processors(&shared, config.max_frames(), &mut send_offsets)
                {
                    drop(nodes.insert(node, processor));
                }
                for (node, processor) in built.tap_processors() {
                    drop(nodes.insert(node, processor));
                }
                let BuiltGraph { plan, graph, .. } = built;
                let mut exec = Executor::new(plan, nodes);
                if let Some((pool, parallel)) = pool {
                    let parallel = if config.mode == ProcessMode::Offline {
                        parallel.offline()
                    } else {
                        *parallel
                    };
                    exec.set_pool(Some(Arc::clone(pool)), parallel);
                }
                (Some(exec), Some(graph))
            }
        };
        let mut plan = Self {
            generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
            config,
            tempo,
            units,
            ids,
            kinds,
            no_output,
            solos,
            order,
            owners,
            links,
            master,
            live_touched: Vec::with_capacity(lookup.len()),
            live_overflow: 0,
            monitors,
            lookup,
            shared,
            patterns,
            meters,
            exec,
            graph,
            cue,
            cue_tracks,
            write_tracks,
            pattern_meters: PatternMeters::default(),
            modulation,
            mod_tracks,
            mod_cell: 0,
            tapped: false,
            latency: 0,
            master_input_latency: 0,
            send_offsets,
            tail,
            skipped: Vec::new(),
            lane_wakes: Vec::new(),
            track_wakes: Vec::new(),
            host_edit_wakes: Vec::new(),
            tempo_follow: TempoFollow::Beats,
            content_wait: crate::render::ContentWait::EXPORT,
        };
        plan.apply_latency();
        plan
    }

    /// Reads the compensation result of the current graph plan into the tracks.
    fn apply_latency(&mut self) {
        let (Some(exec), Some(graph)) = (self.exec.as_ref(), self.graph.as_ref()) else {
            self.latency = 0;
            self.master_input_latency = 0;
            return;
        };
        let report = exec.plan().latency();
        self.latency = report.total;
        self.master_input_latency = self
            .master
            .map_or(0, |master| graph.input_latency(report, master));
        for (index, cell) in self.units.iter().enumerate() {
            if let Some(mut unit) = cell.try_borrow() {
                let TrackUnit { node, state } = &mut *unit;
                node.offset_in =
                    i64::from(graph.input_latency(report, index)) + node.hardware_delay;
                for part in &mut state.parts {
                    part.offset_in = i64::from(graph.input_latency(report, part.node));
                    part.set_align(usize::try_from(node.hardware_delay).unwrap_or(0));
                }
            }
        }
        for (node, offset) in &self.send_offsets {
            offset.store(
                i64::from(PlanGraph::node_input_latency(report, *node)),
                Ordering::Relaxed,
            );
        }
        // Cue sends line up with the send of the track with the most plug-in and outboard delay.
        let latency_of = |index: usize| {
            let Some(unit) = self.units.get(index).and_then(|cell| cell.try_borrow()) else {
                return 0u32;
            };
            let own = unit
                .node
                .inserts
                .iter()
                .filter(|s| !s.bypass)
                .fold(0u32, |sum, s| sum.saturating_add(s.latency))
                .saturating_add(unit.node.hardware_latency);
            graph.input_latency(report, index).saturating_add(own)
        };
        let target = self
            .cue_tracks
            .iter()
            .map(|&index| latency_of(index))
            .max()
            .unwrap_or(0);
        for &index in &self.cue_tracks {
            let frames = usize::try_from(target.saturating_sub(latency_of(index)))
                .unwrap_or(0)
                .min(MAX_ALIGN_FRAMES);
            if let Some(mut unit) = self.units.get(index).and_then(|cell| cell.try_borrow()) {
                for send in &mut unit.state.cue {
                    if send.delay.len() != frames {
                        send.delay = aux_tap::TapDelay::new(frames);
                    }
                }
            }
        }
    }

    /// Starts a device chunk of `frames` for the cue mixes. Real-time safe.
    pub(crate) fn begin_cues(&mut self, frames: usize) {
        if self.cue.active {
            self.cue.begin(frames);
        }
    }

    /// Adds the sends the tracks rendered for the segment at frame `offset` of the chunk to
    /// their mixes. Real-time safe.
    pub(crate) fn collect_cues(&mut self, offset: usize) {
        if !self.cue.active {
            return;
        }
        for &index in &self.cue_tracks {
            let Some(unit) = self.units.get(index).and_then(|cell| cell.try_borrow()) else {
                continue;
            };
            for send in &unit.state.cue {
                self.cue.add(send, offset);
            }
        }
    }

    /// Finishes the chunk's cue mixes and adds them to their device output channels (`output`
    /// holds the chunk). Real-time safe.
    pub(crate) fn write_cues(&mut self, output: &mut AudioViewMut<'_>) {
        if !self.cue.active {
            return;
        }
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_precision_loss,
            reason = "block lengths; the release factor is a display value"
        )]
        let release = 0.1f64.powf(output.frames() as f64 / (0.3 * self.config.sample_rate)) as f32;
        let levels = self.cue.finish(output, release);
        for (slot, level) in self.meters.cue.iter().zip(levels) {
            slot[0].store(level[0], Ordering::Relaxed);
            slot[1].store(level[1], Ordering::Relaxed);
        }
    }

    /// Live change of cue mix `mix`. Real-time safe.
    pub(crate) fn set_cue_mix(&mut self, mix: usize, change: CueMixChange) {
        self.cue.apply(mix, change);
    }

    /// Restricts what the plan outputs, for offline stem and freeze renders (a plan with a
    /// target other than [`RenderTarget::Master`] is not meant for live playback). Allocates;
    /// call before sending the plan.
    ///
    /// # Errors
    /// [`TargetError::UnknownTrack`] when the target track is not in the plan,
    /// [`TargetError::Graph`] when the target's graph cannot be built.
    pub fn set_render_target(&mut self, target: RenderTarget) -> Result<(), TargetError> {
        let (id, freeze) = match target {
            RenderTarget::Master => (None, false),
            RenderTarget::Stem(id) => (Some(id), false),
            RenderTarget::Freeze(id) => (Some(id), true),
        };
        let index = match id {
            Some(id) => Some(self.index_of(id).ok_or(TargetError::UnknownTrack(id))?),
            None => None,
        };
        let kind = index
            .and_then(|i| self.kinds.get(i).copied())
            .unwrap_or(TrackKind::Master);
        // A stem of the master is the full mix.
        let index = index.filter(|_| freeze || kind != TrackKind::Master);
        // A source's stem follows its routes to the master, its sends included. The stem of a
        // bus is the bus's own signal, which is not in the mix when it has no output: silence.
        let detached =
            !freeze && !kind.is_source() && index.is_some_and(|i| self.ends_without_output(i));

        let routes = self.graph.as_ref().map_or(&[][..], |g| g.routes.as_slice());
        let (audible, tap) = match index {
            None => (None, None),
            Some(_) if detached => {
                let none = vec![false; self.owners.len()];
                (Some((none.clone(), none)), None)
            }
            Some(index) => {
                let mut audible = vec![false; self.owners.len()];
                if let Some(a) = audible.get_mut(index) {
                    *a = true;
                }
                let is_audible =
                    |audible: &[bool], t: usize| audible.get(t).copied().unwrap_or(false);
                // Upstream: everything feeding the target through audio routes. Downstream:
                // the track's chain to the master. A frozen source track stands alone.
                let upstream = !kind.is_source();
                let mut changed = !(freeze && kind.is_source());
                self.include_parts(&mut audible);
                while changed {
                    changed = false;
                    for route in routes.iter().filter(|r| r.kind == RouteKind::Audio) {
                        let (known, found) = if upstream {
                            (route.destination, route.source)
                        } else {
                            (route.source, route.destination)
                        };
                        if is_audible(&audible, known)
                            && !is_audible(&audible, found)
                            && let Some(a) = audible.get_mut(found)
                        {
                            *a = true;
                            changed = true;
                        }
                    }
                    self.include_parts(&mut audible);
                }
                // The key chains the rendered tracks hear: a track that keys one of them (or
                // feeds such a track through audio) plays into the key alone, so a freeze or
                // a stem holds the key the track heard live, from a key bus too.
                let mut keys = vec![false; self.owners.len()];
                let mut changed = true;
                while changed {
                    changed = false;
                    self.include_parts(&mut keys);
                    // A channel that is heard brings what its pattern hears.
                    for &(part, tap) in &self.links {
                        if (is_audible(&audible, tap) || is_audible(&keys, tap))
                            && !is_audible(&audible, part)
                            && !is_audible(&keys, part)
                            && let Some(k) = keys.get_mut(part)
                        {
                            *k = true;
                            changed = true;
                        }
                    }
                    for route in routes {
                        let wanted = match route.kind {
                            RouteKind::Sidechain => {
                                is_audible(&audible, route.destination)
                                    || is_audible(&keys, route.destination)
                            }
                            RouteKind::Audio => is_audible(&keys, route.destination),
                        };
                        if wanted
                            && !is_audible(&audible, route.source)
                            && !is_audible(&keys, route.source)
                            && let Some(k) = keys.get_mut(route.source)
                        {
                            *k = true;
                            changed = true;
                        }
                    }
                }
                let tap = if freeze {
                    Some((index, TapPoint::Pre))
                } else if kind.is_source() {
                    None
                } else {
                    Some((index, TapPoint::Post))
                };
                (Some((audible, keys)), tap)
            }
        };

        if let (Some(graph), Some(exec)) = (self.graph.as_ref(), self.exec.as_mut()) {
            let plan = graph
                .build_target(
                    audible.as_ref().map(|(a, k)| (a.as_slice(), k.as_slice())),
                    tap,
                )
                .map_err(TargetError::Graph)?;
            drop(exec.swap_plan(Box::new(plan)));
        }
        for (t, cell) in self.units.iter().enumerate() {
            if let Some(mut unit) = cell.try_borrow() {
                unit.node.ignore_solo = index.is_some();
                unit.node.forced = freeze && index == Some(t);
                if unit.node.forced {
                    unit.node.pre_tap = true;
                }
            }
        }
        self.tapped = tap.is_some();
        self.apply_latency();
        Ok(())
    }

    /// Marks the nodes of the patterns of every marked track, and the channels others hear of
    /// them.
    fn include_parts(&self, marked: &mut [bool]) {
        for (node, &owner) in self.owners.iter().enumerate() {
            if marked.get(owner).copied().unwrap_or(false)
                && let Some(mark) = marked.get_mut(node)
            {
                *mark = true;
            }
        }
    }

    /// True when nothing of the track's own signal is in the mix because it, or every way its
    /// audio takes, ends at a track without an output. Allocates.
    fn ends_without_output(&self, track: usize) -> bool {
        let detached = |t: usize| self.no_output.get(t).copied().unwrap_or(false);
        let routes = self.graph.as_ref().map_or(&[][..], |g| g.routes.as_slice());
        let mut seen = vec![false; self.owners.len()];
        let mut waiting = vec![track];
        let mut ended = false;
        while let Some(at) = waiting.pop() {
            if self.kinds.get(at) == Some(&TrackKind::Master) {
                return false;
            }
            match seen.get_mut(at) {
                Some(seen) if !*seen => *seen = true,
                _ => continue,
            }
            if detached(at) {
                ended = true;
                continue;
            }
            for route in routes {
                if route.kind == RouteKind::Audio && route.source == at {
                    waiting.push(route.destination);
                }
            }
        }
        ended
    }

    /// True when a render target taps a track before the master (bus stem, freeze): the
    /// engine's master output gain must not apply.
    #[must_use]
    pub fn bypasses_master(&self) -> bool {
        self.tapped
    }

    /// The graph's execution counters since this plan was built (blocks, nodes processed and
    /// skipped, helper joins of parallel blocks); `None` for a plan without a graph. Atomic
    /// loads only: real-time safe.
    #[must_use]
    pub fn exec_counters(&self) -> Option<hyperion_graph::ExecCounters> {
        self.exec.as_ref().map(Executor::counters)
    }

    /// Worker threads (besides the calling one) this plan's graph may run on: 0 when it runs
    /// on one thread ([`SessionCompiler::set_worker_pool`], [`crate::workers`]).
    #[must_use]
    pub fn worker_count(&self) -> usize {
        self.exec
            .as_ref()
            .and_then(Executor::pool)
            .map_or(0, |pool| pool.num_workers())
    }

    /// Latency of the plan's output in frames: the plug-in delay compensation delays every path
    /// to the longest one, so the audio of timeline position `p` leaves the engine this many
    /// frames after the transport reached `p`. Offline render drops that lead-in; a live host
    /// adds it to the output latency it reports (and to the recorder's latency model).
    #[must_use]
    pub fn latency_frames(&self) -> u32 {
        self.latency
    }

    /// The grid the engine cuts rolling segments on for this plan: 0 (no cut) when nothing is
    /// modulated, else [`MODULATION_GRID`](crate::transport::MODULATION_GRID), so a modulated
    /// control moves at the same timeline samples whatever the device block (playback and
    /// export alike). Real-time safe.
    #[must_use]
    pub fn segment_grid(&self) -> u32 {
        if self
            .modulation
            .as_ref()
            .is_some_and(|m| !m.plan().is_empty())
        {
            crate::transport::MODULATION_GRID
        } else {
            0
        }
    }

    /// Plug-in delay on the way into the master bus (the compensation the master's input gets),
    /// in frames: what a recording made at the device input must be shifted by on top of the
    /// device's round trip. 0 without plug-in delay.
    #[must_use]
    pub fn master_input_latency(&self) -> u32 {
        self.master_input_latency
    }

    /// How long the master output keeps sounding after its sources end: along every route, the
    /// tails ([`Processor::tail`]) of the active inserts add up, and the longest path wins
    /// ([`Tail::Infinite`] when an insert on the way never stops on its own). Read when the
    /// insert was instantiated. A bounce that should include the tail renders that much past
    /// its end; the caller decides (and caps an infinite tail).
    #[must_use]
    pub fn tail(&self) -> Tail {
        self.tail
    }

    /// Waits until every audio clip that plays in the timeline range `[block_start,
    /// block_start + frames)` has the source frames that range reads buffered
    /// ([`ClipReader::wait_ready`]), giving each clip up to `timeout`. Returns how many clips
    /// were still not ready (they would underrun and play silence).
    ///
    /// **Blocks; never call on the audio thread.** Offline render calls it before every block,
    /// so streamed sources render the same as resident ones.
    pub fn wait_for_sources(&mut self, block_start: i64, frames: usize, timeout: Duration) -> u32 {
        hyperion_rt::no_alloc::note_blocking_call();
        let mut not_ready = 0u32;
        for cell in &self.units {
            let Some(mut unit) = cell.try_borrow() else {
                continue;
            };
            let start = block_start.saturating_sub(unit.node.offset_in);
            for clip in &mut unit.node.clips {
                let info = clip.reader.info();
                let window =
                    source_window_warped(&clip.playback, clip.pitch.as_ref(), &info, start, frames);
                let Some((first, len)) = window else {
                    continue;
                };
                if !clip.reader.wait_ready(first, len, timeout) {
                    not_ready = not_ready.saturating_add(1);
                }
            }
        }
        not_ready
    }

    /// The first processor of the plan (a track insert, a clip or pattern channel chain slot,
    /// a pattern lane instrument) whose own content is not ready
    /// ([`Processor::content_state`]): its track, its insert and the state. Bypassed slots do
    /// not count. Off the audio thread (an offline render before its first block).
    pub fn content_not_ready(&self) -> Option<(TrackId, InsertId, hyperion_core::ContentState)> {
        use hyperion_core::ContentState;
        for cell in &self.units {
            let Some(unit) = cell.try_borrow() else {
                continue;
            };
            let node = &unit.node;
            let slots = node
                .inserts
                .iter()
                .chain(
                    node.clips
                        .iter()
                        .filter_map(|c| c.chain.as_ref())
                        .flat_map(|c| c.slots.iter()),
                )
                .chain(node.midi_chains.iter().flat_map(|c| c.chain.slots.iter()))
                .chain(
                    node.pattern_chains
                        .iter()
                        .flat_map(|c| c.chain.slots.iter()),
                );
            for slot in slots.filter(|s| !s.bypass) {
                if let Some(processor) = slot.processor.as_deref() {
                    let state = processor.content_state();
                    if state != ContentState::Ready {
                        return Some((node.id, slot.id, state));
                    }
                }
            }
            for host in &node.lane_hosts {
                let state = host.content_state();
                if state != ContentState::Ready {
                    return Some((node.id, host.id(), state));
                }
            }
        }
        None
    }

    /// Waits until every processor's content is ready
    /// ([`content_not_ready`](Self::content_not_ready)), polling every 5 ms, at most `timeout`, or until `cancel`
    /// says stop. `Err` names the processor that failed to load or is still loading (also on
    /// cancel). Blocks: off the audio thread only.
    ///
    /// # Errors
    /// The track, insert and state of the processor that did not become ready.
    pub fn wait_for_content(
        &self,
        timeout: Duration,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), (TrackId, InsertId, hyperion_core::ContentState)> {
        hyperion_rt::no_alloc::note_blocking_call();
        let started = std::time::Instant::now();
        loop {
            match self.content_not_ready() {
                None => return Ok(()),
                Some(failed @ (_, _, hyperion_core::ContentState::Failed)) => return Err(failed),
                Some(loading) => {
                    if started.elapsed() >= timeout || cancel() {
                        return Err(loading);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The finished block of cue mix `mix` in the current device chunk, for the Control
    /// Room's Phones cue: mix gain and mute applied and metered, as it goes to its own outputs.
    /// `None` when the plan has no cue sends or the mix is off. Call it after the chunk's
    /// segments, before the cue mixes are written. Real-time safe.
    pub(crate) fn cue_feed(&mut self, mix: usize) -> Option<AudioView<'_>> {
        if !self.cue.active {
            return None;
        }
        self.cue
            .settle(cue::release(self.cue.frames(), self.config.sample_rate));
        self.cue.feed(mix)
    }

    /// `true` when every audio clip that plays in the timeline range `[block_start,
    /// block_start + frames)` has the source frames that range reads buffered
    /// ([`ClipReader::ready`]); a clip that is not ready takes the call as a hint to load
    /// them. Real-time safe: the audio thread asks before it starts the transport.
    pub fn sources_ready(&mut self, block_start: i64, frames: usize) -> bool {
        let mut ready = true;
        for cell in &self.units {
            let Some(mut unit) = cell.try_borrow() else {
                continue;
            };
            let start = block_start.saturating_sub(unit.node.offset_in);
            for clip in &mut unit.node.clips {
                let info = clip.reader.info();
                let window =
                    source_window_warped(&clip.playback, clip.pitch.as_ref(), &info, start, frames);
                if let Some((first, len)) = window {
                    // Every clip is asked, also after one was not ready: each loads its range.
                    ready &= clip.reader.ready(first, len);
                }
            }
        }
        ready
    }

    /// How the transport follows when this plan swaps in a tempo map unlike the playing one
    /// (default [`TempoFollow::Beats`]). Set it on the plan of a tempo change before sending:
    /// the new tempo, the clips that follow it and the transport move in the same block.
    pub fn set_tempo_follow(&mut self, follow: TempoFollow) {
        self.tempo_follow = follow;
    }

    /// See [`set_tempo_follow`](Self::set_tempo_follow).
    pub fn tempo_follow(&self) -> TempoFollow {
        self.tempo_follow
    }

    /// How an offline render of this plan waits for processors' own content before its first
    /// block (default [`ContentWait::EXPORT`](crate::render::ContentWait::EXPORT): up to two
    /// minutes, then fail). A preview sets
    /// [`ContentWait::PREVIEW`](crate::render::ContentWait::PREVIEW): a short wait, then it
    /// renders what is there. Live playback does not wait.
    pub fn set_content_wait(&mut self, wait: crate::render::ContentWait) {
        self.content_wait = wait;
    }

    /// See [`set_content_wait`](Self::set_content_wait).
    pub fn content_wait(&self) -> crate::render::ContentWait {
        self.content_wait
    }

    /// Unique identity of this plan.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The configuration the plan was compiled for.
    pub fn config(&self) -> &PlanConfig {
        &self.config
    }

    /// The tempo map the plan was compiled with (becomes the engine's map on swap).
    pub fn tempo_map(&self) -> &TempoMap {
        &self.tempo
    }

    /// Track ids in dependency order (sources before the buses they feed, master last).
    pub fn processing_order(&self) -> Vec<TrackId> {
        self.order
            .iter()
            .filter_map(|i| self.ids.get(*i).copied())
            .collect()
    }

    /// Ids of every insert in the plan.
    pub fn insert_ids(&self) -> Vec<InsertId> {
        let mut ids = Vec::new();
        for cell in &self.units {
            if let Some(unit) = cell.try_borrow() {
                ids.extend(unit.node.inserts.iter().map(|s| s.id));
                ids.extend(unit.node.lane_hosts.iter().map(LaneHost::id));
                let chains = unit
                    .node
                    .clips
                    .iter()
                    .filter_map(|c| c.chain.as_ref())
                    .chain(unit.node.midi_chains.iter().map(|c| &c.chain))
                    .chain(unit.node.pattern_chains.iter().map(|c| &c.chain));
                for chain in chains {
                    ids.extend(chain.slots.iter().map(|s| s.id));
                }
            }
        }
        // An insert that could not run is created again by the next compile.
        ids.retain(|id| !self.skipped.iter().any(|s| s.insert == *id));
        ids
    }

    /// The inserts, lane instruments and chain slots whose processor refused the configuration
    /// (`Processor::prepare` failed). Their slots stay in the plan, switched off and silent, so
    /// the rest of the session plays; name them to the user. The next compile tries them
    /// again.
    pub fn skipped_inserts(&self) -> &[SkippedInsert] {
        &self.skipped
    }

    /// The meter bank this plan writes (keep a clone before sending the plan).
    pub fn meters(&self) -> Arc<MeterBank> {
        Arc::clone(&self.meters)
    }

    /// `true` when the plan can run in an engine with `config`.
    pub fn is_compatible(&self, config: &EngineConfig) -> bool {
        (self.config.sample_rate - config.sample_rate).abs() <= 1e-6
            && self.config.max_block_frames >= config.max_block_frames
    }

    /// `true` when a track monitors a device input. Real-time safe.
    pub(crate) fn monitors_input(&self) -> bool {
        !self.monitors.is_empty()
    }

    /// Hands frames `start..start + frames` of the device input to the tracks that monitor
    /// it, for the next segment. Real-time safe.
    pub(crate) fn set_monitor_input(&mut self, input: &AudioView<'_>, start: usize, frames: usize) {
        for &(index, left, right) in &self.monitors {
            let Some(mut unit) = self.units.get(index).and_then(|cell| cell.try_borrow()) else {
                continue;
            };
            let state = &mut unit.state;
            let n = frames.min(state.monitor.capacity());
            state.monitor.set_frames(n);
            for (ch, source) in [left, right.unwrap_or(left)].into_iter().enumerate() {
                let samples = input
                    .get_channel(usize::from(source))
                    .and_then(|c| c.get(start..start + n));
                match samples {
                    Some(samples) => state.monitor.channel_mut(ch).copy_from_slice(samples),
                    None => state.monitor.channel_mut(ch).fill(0.0),
                }
            }
            state.monitor_frames = n;
        }
    }

    /// Replaces the pattern set the plan's pattern clips play and returns the old one (to be
    /// dropped off the audio thread). The players keep their voices and positions: notes that
    /// sound and are still in the new set go on (with their new length), the others end, and
    /// new notes under the playhead start. The plan must have
    /// been compiled with a pattern set of the same shape (pattern clips, plug-in lanes and
    /// mixer chains are part of the plan); a plan compiled without patterns only stores the
    /// set. Real-time safe.
    pub(crate) fn set_patterns(
        &mut self,
        set: Arc<PatternSetSnapshot>,
    ) -> Option<Arc<PatternSetSnapshot>> {
        let mut everywhere = true;
        for cell in &self.units {
            let Some(mut unit) = cell.try_borrow() else {
                everywhere = false;
                continue;
            };
            if let Some(player) = unit.state.pattern.as_mut() {
                // The players compare what sounds with the new set at their next render.
                player.pattern_set_changed();
                for part in &mut unit.state.parts {
                    part.player.pattern_set_changed();
                }
                // The reference dropped here is not the last one: the plan still holds the
                // old set until the line below hands it back.
                unit.state.patterns = Some(Arc::clone(&set));
            }
        }
        let old = self.patterns.replace(set);
        if everywhere {
            return old;
        }
        // A track could not be reached (the graph does not run between blocks, so this does
        // not happen). It still plays the old set and would free it on the audio thread
        // when it lets go of it later: the old set is kept alive for good instead.
        debug_assert!(false, "a track was busy while the pattern set changed");
        if let Some(old) = old {
            core::mem::forget(old);
        }
        None
    }

    /// The pattern set the plan plays.
    #[must_use]
    pub fn patterns(&self) -> Option<&Arc<PatternSetSnapshot>> {
        self.patterns.as_ref()
    }

    /// Adds `audio` (a mono view plays on both sides) to the direct input of source track
    /// `track`, from frame `offset` of the next segment on: it joins the track in front of
    /// its inserts, like the monitored device input. `false` when the track is not there,
    /// takes no direct input or the frames lie beyond its block. Real-time safe.
    pub(crate) fn add_direct_input(
        &mut self,
        track: TrackId,
        offset: usize,
        audio: &AudioView<'_>,
    ) -> bool {
        let Some(index) = self.index_of(track) else {
            return false;
        };
        let Some(mut unit) = self.units.get(index).and_then(|cell| cell.try_borrow()) else {
            return false;
        };
        let state = &mut unit.state;
        let capacity = state.monitor.capacity();
        if capacity < 2 || offset >= capacity {
            return false;
        }
        let n = audio.frames().min(capacity - offset);
        if n == 0 {
            return false;
        }
        let end = offset + n;
        // Frames the buffer did not hold yet start silent.
        let held = state.monitor_frames;
        if end > held {
            state.monitor.set_frames(end);
            for ch in 0..state.monitor.num_channels() {
                if let Some(new) = state.monitor.channel_mut(ch).get_mut(held..end) {
                    new.fill(0.0);
                }
            }
            state.monitor_frames = end;
        }
        for ch in 0..state.monitor.num_channels() {
            let source = audio
                .get_channel(ch)
                .or_else(|| audio.get_channel(0))
                .and_then(|samples| samples.get(..n));
            let target = state.monitor.channel_mut(ch).get_mut(offset..end);
            if let (Some(source), Some(target)) = (source, target) {
                for (t, s) in target.iter_mut().zip(source) {
                    *t += *s;
                }
            }
        }
        true
    }

    /// Queues a live MIDI event (at a frame of the next segment) for instrument track
    /// `track`; `false` when the track is not there, is no instrument track or its inbox is
    /// full (an event lost to a full inbox is counted, see
    /// [`take_live_overflow`](Self::take_live_overflow)). Real-time safe.
    pub(crate) fn push_live_midi(&mut self, track: TrackId, event: Event) -> bool {
        let Some(index) = self.index_of(track) else {
            return false;
        };
        let Some(mut unit) = self.units.get(index).and_then(|cell| cell.try_borrow()) else {
            return false;
        };
        if unit.state.live.push(event).is_err() {
            drop(unit);
            self.live_overflow += 1;
            return false;
        }
        if !self.live_touched.contains(&index)
            && self.live_touched.len() < self.live_touched.capacity()
        {
            self.live_touched.push(index);
        }
        true
    }

    /// Plays a preview note on lane `lane` of pattern `pattern` ([`Command::PatternLaneNote`]):
    /// a plug-in lane goes to the first track that hosts its instrument (the track Pattern mode
    /// plays into, or in Song mode the one that plays the pattern in clips), any other lane to
    /// that track, else to the first track with a pattern player. `false` when no track has
    /// one, the track is busy or its queue is full. Real-time safe.
    ///
    /// [`Command::PatternLaneNote`]: crate::protocol::Command::PatternLaneNote
    pub(crate) fn pattern_lane_note(&mut self, pattern: u8, lane: u32, body: EventBody) -> bool {
        self.pattern_lane_note_at(pattern, lane, body, 0)
    }

    /// [`pattern_lane_note`](Self::pattern_lane_note) at frame `frame` of the next segment (a
    /// live lane note, [`crate::engine::LiveMidiSender::send_lane`]). Real-time safe.
    pub(crate) fn pattern_lane_note_at(
        &mut self,
        pattern: u8,
        lane: u32,
        body: EventBody,
        frame: u32,
    ) -> bool {
        // 3: hosts the lane's instrument, 2: the pattern target, 1: any pattern player.
        let mut chosen = None;
        let mut rank = 0u8;
        for cell in &self.units {
            let Some(unit) = cell.try_borrow() else {
                continue;
            };
            if unit.state.pattern.is_none() {
                continue;
            }
            let hosts = unit
                .state
                .patterns
                .as_deref()
                .and_then(|set| set.lane_generator(pattern, lane))
                .is_some_and(|g| unit.node.lane_hosts.iter().any(|h| h.generator() == g));
            let r = if hosts {
                3
            } else if unit.node.plays_pattern {
                2
            } else {
                1
            };
            if r > rank {
                rank = r;
                chosen = Some(cell);
                if r == 3 {
                    break;
                }
            }
        }
        let Some(mut unit) = chosen.and_then(|cell| cell.try_borrow()) else {
            return false;
        };
        let TrackState {
            pattern: own,
            parts,
            ..
        } = &mut unit.state;
        parts
            .iter_mut()
            .find(|part| part.pattern == pattern)
            .map(|part| &mut part.player)
            .or(own.as_mut())
            .is_some_and(|player| player.preview_note_at(pattern, lane, body, frame))
    }

    /// Sounding pattern voices (sample and synth voices of every track's pattern player,
    /// layers and lane previews included) after the last block. A track the graph still
    /// holds is skipped (it does not happen between blocks). Real-time safe: one try-borrow
    /// per track and a scan of each player's fixed voice banks, no allocation or lock.
    pub(crate) fn active_pattern_voices(&self) -> usize {
        self.units
            .iter()
            .filter_map(|cell| cell.try_borrow())
            .map(|unit| {
                let parts = unit.state.parts.iter().map(|part| &part.player);
                unit.state
                    .pattern
                    .iter()
                    .chain(parts)
                    .map(|p| p.active_voices())
                    .sum::<usize>()
            })
            .sum()
    }

    /// How many live MIDI events (keyboard, Clip Stage, looper) found their track's inbox
    /// of [`LIVE_EVENT_CAPACITY`] events per segment full since the last call; resets the
    /// count. Real-time safe.
    pub(crate) fn take_live_overflow(&mut self) -> u64 {
        core::mem::take(&mut self.live_overflow)
    }

    /// Empties the live MIDI inboxes filled for the previous segment. Real-time safe.
    pub(crate) fn clear_live_midi(&mut self) {
        for &index in &self.live_touched {
            if let Some(mut unit) = self.units.get(index).and_then(|cell| cell.try_borrow()) {
                unit.state.live.clear();
            }
        }
        self.live_touched.clear();
    }

    /// Index of track `id`. Real-time safe (binary search).
    pub(crate) fn index_of(&self, id: TrackId) -> Option<usize> {
        self.lookup
            .binary_search_by_key(&id, |(t, _)| *t)
            .ok()
            .and_then(|i| self.lookup.get(i))
            .map(|(_, index)| *index)
    }

    /// Applies a live parameter change. Returns `false` when the track (or insert) is unknown
    /// or the change does not apply to it. Real-time safe.
    pub(crate) fn apply_change(&mut self, id: TrackId, change: TrackChange) -> bool {
        if let TrackChange::SendGain { destination, gain } = change {
            return self.shared.set_send_gain(id, destination, gain);
        }
        let Some(index) = self.index_of(id) else {
            return false;
        };
        let Some(mut unit) = self.units.get(index).and_then(|cell| cell.try_borrow()) else {
            return false;
        };
        let TrackUnit { node: track, state } = &mut *unit;
        if track.deactivated && matches!(change, TrackChange::Mute(_) | TrackChange::Solo(_)) {
            // A deactivated track stays silent and out of the solo set until it is
            // reactivated (a new plan); the change is taken and has no effect.
            return true;
        }
        match change {
            TrackChange::Volume(v) => {
                track.volume = sanitize_volume(v);
                state.fader.set_volume(track.volume);
            }
            TrackChange::VcaGain(g) => {
                track.vca_gain = sanitize_vca_gain(g);
                state.vca.glide(track.vca_gain);
            }
            TrackChange::Pan(p) => {
                track.pan = sanitize_pan(p);
                state.fader.set_pan(track.pan);
            }
            TrackChange::Mute(m) => track.mute = m,
            TrackChange::Solo(s) => {
                if !track.kind.is_source() {
                    return true;
                }
                track.solo = s;
                if let Some(flag) = self.solos.get_mut(index) {
                    *flag = s;
                }
                self.shared.set_any_solo(self.solos.iter().any(|s| *s));
            }
            TrackChange::SoloSafe(safe) => track.solo_safe = safe,
            TrackChange::MidiOffset(ms) => {
                track.midi_offset = midi_offset_frames(ms, self.config.sample_rate);
            }
            TrackChange::Mono(m) => track.mono = m,
            // A new plan carries it (`SessionDesc::apply_plan_change`).
            TrackChange::HardwareLatency(_) => return false,
            TrackChange::InsertLevels { insert, levels } => {
                // An insert of the track or a slot of one of its pattern mixer chains.
                let Some(slot) = track
                    .inserts
                    .iter_mut()
                    .find(|s| s.id == insert)
                    .or_else(|| {
                        track
                            .pattern_chains
                            .iter_mut()
                            .flat_map(|h| h.chain.slots.iter_mut())
                            .find(|s| s.id == insert)
                    })
                else {
                    return false;
                };
                match slot.levels.as_mut() {
                    Some(running) => running.set(levels),
                    None => {
                        slot.levels = Some(HostLevelsRt::new(levels, self.config.sample_rate));
                    }
                }
            }
            TrackChange::InstrumentHost(settings) => {
                if track.kind != TrackKind::Instrument {
                    return false;
                }
                match state.instrument_host.as_mut() {
                    Some(running) => running.set(settings),
                    None => {
                        state.instrument_host =
                            Some(InstrumentHostRt::new(settings, self.config.sample_rate));
                    }
                }
            }
            TrackChange::InsertInstrumentHost { insert, host } => {
                let first = track.inserts.first().is_some_and(|s| s.id == insert);
                if first && track.kind == TrackKind::Instrument {
                    match state.instrument_host.as_mut() {
                        Some(running) => running.set(host),
                        None => {
                            state.instrument_host =
                                Some(InstrumentHostRt::new(host, self.config.sample_rate));
                        }
                    }
                } else {
                    let Some(later) = track
                        .inserts
                        .iter_mut()
                        .find(|s| s.id == insert)
                        .and_then(|s| s.instrument.as_deref_mut())
                    else {
                        return false;
                    };
                    later.set_host(host, self.config.sample_rate);
                }
            }
            TrackChange::InsertBypass { insert, bypass } => {
                let Some(slot) = track.inserts.iter_mut().find(|s| s.id == insert) else {
                    return false;
                };
                match slot.auto.as_mut().filter(|a| a.has_switch()) {
                    Some(auto) => auto.set_switch(!bypass),
                    None => slot.bypass = bypass,
                }
            }
            TrackChange::InsertMix { insert, mix } => {
                // The instrument of an instrument track has no mix of its own.
                let instrument = track.kind == TrackKind::Instrument
                    && track.inserts.first().is_some_and(|s| s.id == insert);
                let Some(slot) = track.inserts.iter_mut().find(|s| s.id == insert) else {
                    return false;
                };
                if slot.dry.is_none() || instrument {
                    return false;
                }
                slot.mix = sanitize_mix(mix);
            }
            TrackChange::InsertReset { insert } => {
                let Some(slot) = track.inserts.iter_mut().find(|s| s.id == insert) else {
                    return false;
                };
                slot.reset = true;
            }
            TrackChange::InsertSuspend { insert, suspended } => {
                let Some(slot) = track.inserts.iter_mut().find(|s| s.id == insert) else {
                    return false;
                };
                // Track changes are applied between blocks: no `process` call is under way.
                suspend_slot(slot, suspended, &self.meters);
            }
            TrackChange::ClipInsertSuspend {
                midi,
                clip,
                insert,
                suspended,
            } => {
                let Some(slot) = clip_chain_slot(track, midi, clip, insert) else {
                    return false;
                };
                let resumed = slot.suspended && !suspended;
                suspend_slot(slot, suspended, &self.meters);
                if resumed {
                    // Back in the path: its first run cross-fades from the signal that passed
                    // it by (`run_chain`) instead of fading in from silence.
                    slot.guard.failed = false;
                }
            }
            TrackChange::ClipInsertMix {
                midi,
                clip,
                insert,
                mix,
            } => {
                let Some(slot) = clip_chain_slot(track, midi, clip, insert) else {
                    return false;
                };
                if slot.dry.is_none() {
                    return false;
                }
                slot.mix = sanitize_mix(mix);
            }
            TrackChange::AllNotesOff => state.notes_off = true,
            TrackChange::Console { param, value } => {
                let Some(console) = track.console.as_mut() else {
                    return false;
                };
                return console.set(param, value);
            }
            // Applied above, before the track is looked up.
            TrackChange::SendGain { .. } => return false,
            TrackChange::MasterStage { param, value } => {
                let Some(stage) = track.master_stage.as_mut() else {
                    return false;
                };
                return stage.set(param, value);
            }
            TrackChange::PatternConsole {
                pattern,
                channel,
                param,
                value,
            } => {
                let Some(host) = track
                    .pattern_consoles
                    .iter_mut()
                    .find(|h| h.pattern == pattern && h.channel == channel)
                else {
                    return false;
                };
                return host.console.set(param, value);
            }
        }
        true
    }

    /// Drops the meters of every track and cue mix to zero, held state included. A track whose
    /// unit is borrowed elsewhere keeps its meter. Real-time safe.
    pub(crate) fn reset_meters(&mut self) {
        for cell in &self.units {
            if let Some(mut unit) = cell.try_borrow() {
                unit.state.meter.reset();
                unit.state.pre_fader_meter.reset();
                unit.state.rms.iter_mut().for_each(RmsMeter::reset);
                unit.state.vu.iter_mut().for_each(RmsMeter::reset);
                unit.state.short_term.reset();
                unit.state.short_term_listen = 0;
                unit.state.tap_listen = 0;
            }
        }
        self.cue.reset_meters();
        self.pattern_meters.reset();
        self.meters.clear_levels();
    }

    /// Moves the macro knob `source_id` of the modulation ([`crate::modulation`]) without a new
    /// plan; the tracks hear it from the next segment. Real-time safe.
    pub fn set_macro(&mut self, source_id: u32, value: f32) {
        if let Some(modulation) = self.modulation.as_mut() {
            modulation.set_macro(source_id, value);
        }
    }

    /// Publishes the value of the external modulation sources with `key` (an Energy Follower
    /// plug-in). Real-time safe.
    pub fn publish_modulation(&mut self, key: u64, value: f32) {
        if let Some(modulation) = self.modulation.as_mut() {
            modulation.publish_external(key, value);
        }
    }

    /// What the modulated controls of this plan do, lock-free: the base and the value in use
    /// per target, for the modulation panel and for saving the bases of modulated parameters.
    /// Take it before sending the plan. `None` when the plan modulates nothing.
    pub fn modulation_monitor(&self) -> Option<Arc<ModulationMonitor>> {
        self.modulation.as_ref().map(|m| Arc::clone(m.monitor()))
    }

    /// A user move of a modulated insert parameter
    /// ([`Command::SetParameterBase`](crate::protocol::Command::SetParameterBase)). A
    /// parameter the control side did not name, on a track whose mode writes, goes to a spare
    /// lane when it is touched ([`lane_write::LaneWriteRt::touch_spare`]). `false` when
    /// neither takes it. Real-time safe.
    pub(crate) fn set_parameter_base(
        &mut self,
        id: TrackId,
        slot: i32,
        parameter: i32,
        value: f32,
    ) -> bool {
        let Some(index) = self.index_of(id) else {
            return false;
        };
        let Some(mut unit) = self.units.get(index).and_then(|cell| cell.try_borrow()) else {
            return false;
        };
        let state = &mut unit.state;
        if state
            .modulation
            .as_mut()
            .is_some_and(|m| m.set_base(slot, parameter, value))
        {
            return true;
        }
        state
            .lane_write
            .as_mut()
            .is_some_and(|w| w.touch_spare(id, slot, parameter, value))
    }

    /// Frees the spare lanes of every track without logging (a new project). Real-time safe.
    pub(crate) fn forget_spares(&mut self) {
        for cell in &self.units {
            if let Some(mut unit) = cell.try_borrow()
                && let Some(write) = unit.state.lane_write.as_mut()
            {
                write.forget_spares();
            }
        }
    }

    /// Takes over continuity state from the running plan `old` (fader, meter, MIDI note state
    /// and clip readers per track id; running processors per insert id; compensation delay
    /// history per track). Real-time safe: moves and swaps only.
    pub(crate) fn adopt(&mut self, old: &mut Self) {
        // The play mode is the engine's, not the session's.
        self.shared.set_song(old.shared.song());
        self.shared.set_scrubbing(old.shared.scrubbing());
        // Modulation sources go on where they were (free clock, followers, note envelopes).
        let carry_modulation = match (self.modulation.as_mut(), old.modulation.as_ref()) {
            (Some(modulation), Some(old_modulation)) => {
                modulation.adopt(old_modulation);
                modulation.continues(old_modulation)
            }
            _ => false,
        };
        for (t, cell) in self.units.iter().enumerate() {
            let Some(mut unit) = cell.try_borrow() else {
                continue;
            };
            let TrackUnit { node: track, state } = &mut *unit;
            let previous = self
                .ids
                .get(t)
                .and_then(|id| old.index_of(*id))
                .and_then(|o| old.units.get(o))
                .and_then(|cell| cell.try_borrow());
            if let Some(mut previous) = previous {
                let TrackUnit {
                    node: old_track,
                    state: old_state,
                } = &mut *previous;
                core::mem::swap(&mut state.fader, &mut old_state.fader);
                core::mem::swap(&mut state.vca, &mut old_state.vca);
                core::mem::swap(&mut state.dim, &mut old_state.dim);
                core::mem::swap(&mut state.meter, &mut old_state.meter);
                core::mem::swap(&mut state.rms, &mut old_state.rms);
                core::mem::swap(&mut state.vu, &mut old_state.vu);
                core::mem::swap(&mut state.short_term, &mut old_state.short_term);
                core::mem::swap(
                    &mut state.short_term_listen,
                    &mut old_state.short_term_listen,
                );
                core::mem::swap(&mut state.tap_listen, &mut old_state.tap_listen);
                core::mem::swap(&mut state.player, &mut old_state.player);
                // The pitch stage goes on with its history and glides.
                if let (Some(pitch), Some(old_pitch)) =
                    (state.track_pitch.as_mut(), old_state.track_pitch.as_mut())
                    && pitch.sample_rate().to_bits() == old_pitch.sample_rate().to_bits()
                {
                    core::mem::swap(pitch, old_pitch);
                }
                // Held notes and the running gain of the instrument's host controls.
                if let (Some(host), Some(old_host)) = (
                    state.instrument_host.as_mut(),
                    old_state.instrument_host.as_ref(),
                ) {
                    host.carry_from(old_host);
                }
                tuning::carry(&mut state.tuning, old_state.tuning.as_deref());
                // An insert the control side works on stays out of the path; a reset that
                // was asked for still happens.
                for slot in &mut track.inserts {
                    if let Some(old_slot) = old_track.inserts.iter().find(|s| s.id == slot.id) {
                        slot.suspended = old_slot.suspended;
                        // A fade out or a resume cross-fade still due happens in the new plan.
                        slot.suspend_fade = old_slot.suspend_fade;
                        slot.reset = old_slot.reset;
                        slot.quiet_blocks = old_slot.quiet_blocks;
                        slot.asleep = old_slot.asleep && old_slot.idle == slot.idle;
                        slot.ring = old_slot.ring;
                        // Open write passes of the parameter lanes go on.
                        for lane in &mut slot.param_lanes {
                            if let Some(old_lane) =
                                old_slot.param_lanes.iter().find(|l| l.param == lane.param)
                            {
                                lane.writer = old_lane.writer;
                            }
                        }
                        if slot.suspended {
                            self.meters.set_insert_suspended(slot.status, true);
                        }
                    }
                }
                state.notes_off = old_state.notes_off;
                state.held = old_state.held;
                state.port_held = old_state.port_held;
                // A MIDI route that came or went: the notes it brought or took away are let go
                // (the target's held notes include what the sender sent).
                if track.midi_send != old_track.midi_send || track.midi_from != old_track.midi_from
                {
                    state.notes_off = true;
                }
                // Running trims and the learned match of the same inserts; what a later
                // instrument's stream announced and the notes its host pitch holds.
                for slot in &mut track.inserts {
                    let old_slot = old_track.inserts.iter().find(|s| s.id == slot.id);
                    if let (Some(levels), Some(old_levels)) = (
                        slot.levels.as_mut(),
                        old_slot.and_then(|s| s.levels.as_ref()),
                    ) {
                        levels.carry_from(old_levels);
                    }
                    if let (Some(instrument), Some(old_instrument)) = (
                        slot.instrument.as_mut(),
                        old_slot.and_then(|s| s.instrument.as_ref()),
                    ) {
                        instrument.carry_from(old_instrument);
                    }
                    if let (Some(tuning), Some(old_tuning)) = (
                        slot.tuning.as_mut(),
                        old_slot.and_then(|s| s.tuning.as_ref()),
                    ) {
                        tuning.carry_from(old_tuning);
                    }
                }
                // What the instrument's MIDI stream announced so far stays known.
                if let (Some(mpe), Some(old_mpe)) = (state.mpe.as_mut(), old_state.mpe.as_ref()) {
                    mpe.carry_from(old_mpe);
                }
                if let (Some(filter), Some(old_filter)) =
                    (state.midi_filter.as_mut(), old_state.midi_filter.as_ref())
                {
                    filter.adopt(old_filter);
                }
                // Modulated controls keep their running values.
                if carry_modulation
                    && let (Some(modulation), Some(old_modulation)) =
                        (state.modulation.as_mut(), old_state.modulation.as_ref())
                {
                    modulation.adopt(old_modulation);
                }
                // Open write passes go on.
                if let (Some(write), Some(old_write)) =
                    (state.lane_write.as_mut(), old_state.lane_write.as_mut())
                {
                    let inserts = &track.inserts;
                    write.adopt(old_write, |key| {
                        inserts
                            .iter()
                            .flat_map(|s| s.param_lanes.iter())
                            .any(|l| l.key == Some(key))
                    });
                }
                // Driven parameter values and adopted controllers stay.
                if let (Some(remote), Some(old_remote)) =
                    (state.remote.as_mut(), old_state.remote.as_ref())
                {
                    remote.carry_from(old_remote);
                }
                cross::adopt_patterns(state, old_state);
                state.fader.set_volume(track.volume);
                state.fader.set_pan(track.pan);
                state.vca.glide(track.vca_gain);
                carry_readers(&mut track.clips, &mut old_track.clips);
                // Running clip chain processors, wherever their clip sits on the old track.
                for chain in clip_chains_mut(track) {
                    adopt_clip_chain(chain, old_track, &self.meters);
                }
                adopt_volume_gate(&mut track.volume_gate, &mut old_track.volume_gate);
                // Pattern channel consoles keep their state; a new one ramps in.
                for host in &mut track.pattern_consoles {
                    match old_track
                        .pattern_consoles
                        .iter_mut()
                        .find(|h| h.pattern == host.pattern && h.channel == host.channel)
                    {
                        Some(old_host) => {
                            host.console.adopt(&old_host.console);
                            host.ran = old_host.ran;
                            adopt_volume_gate(&mut host.volume_gate, &mut old_host.volume_gate);
                        }
                        None => {
                            host.console.start_from(1.0);
                            // The channel was playing without a host: `chunk_at` must not take
                            // it for one that was silent and undo the glide.
                            host.ran = true;
                            if let Some(gate) = host.volume_gate.as_mut() {
                                gate.glide_in();
                            }
                        }
                    }
                }
                // Effect tails of pattern mixer chains stay known.
                for host in &mut track.pattern_chains {
                    if let Some(old_host) = old_track
                        .pattern_chains
                        .iter()
                        .find(|h| h.pattern == host.pattern && h.channel == host.channel)
                    {
                        host.carry_from(old_host);
                    }
                }
                // The running MIDI FX processor of the same chain.
                if let (Some(fx), Some(old_fx)) =
                    (track.midi_fx.as_mut(), old_track.midi_fx.as_mut())
                    && fx.processor.is_none()
                    && fx.home.same(&old_fx.home)
                {
                    fx.processor = old_fx.processor.take();
                }
                for host in &mut track.lane_hosts {
                    if let Some(old_host) = old_track
                        .lane_hosts
                        .iter_mut()
                        .find(|h| h.id() == host.id())
                    {
                        host.adopt(old_host);
                    }
                }
                if let (Some(levels), Some(old_levels)) =
                    (track.chain_levels.as_mut(), old_track.chain_levels.as_mut())
                {
                    levels.adopt(old_levels);
                }
                match (track.console.as_mut(), old_track.console.as_ref()) {
                    (Some(console), Some(old_console)) => console.adopt(old_console),
                    (Some(console), None) => {
                        // The strip's first console block on a playing track: start as a
                        // pass-through and ramp in. In front of the chain the console's trim
                        // takes over the chain input gain, so it starts at the gain the chain
                        // gave up and the level holds; behind an instrument nothing moved.
                        let behind_instrument = track.kind == crate::session::TrackKind::Instrument
                            && !track.inserts.is_empty();
                        let front =
                            |levels: Option<&TrackChainRt>| levels.map_or(1.0, |l| l.input_gain);
                        let start = if behind_instrument {
                            1.0
                        } else {
                            front(old_track.chain_levels.as_ref())
                                / front(track.chain_levels.as_ref()).max(1e-6)
                        };
                        console.start_from(start);
                    }
                    _ => {}
                }
                // The master stage runs on: its envelopes and the limiter's delay line move
                // over, the settings come from this plan.
                if let (Some(stage), Some(old_stage)) =
                    (track.master_stage.as_mut(), old_track.master_stage.as_mut())
                {
                    stage.adopt(old_stage);
                }
                for slot in track.inserts.iter_mut().filter(|s| s.processor.is_none()) {
                    if let Some(old_slot) = old_track.inserts.iter_mut().find(|s| s.id == slot.id) {
                        slot.processor = old_slot.processor.take();
                        slot.guard = old_slot.guard;
                        slot.adopt_dry(old_slot);
                    }
                }
            }
            // Clips, patterns and lane instruments moved to another track (or whose old track is
            // gone): search the whole old plan.
            for host in track.pattern_chains.iter_mut().filter(|h| h.chain.waits()) {
                for cell in &old.units {
                    if let Some(other) = cell.try_borrow()
                        && let Some(old_host) = other
                            .node
                            .pattern_chains
                            .iter()
                            .find(|h| h.pattern == host.pattern && h.channel == host.channel)
                    {
                        host.carry_from(old_host);
                        break;
                    }
                }
            }
            for chain in clip_chains_mut(track) {
                for cell in &old.units {
                    if !chain.waits() {
                        break;
                    }
                    if let Some(mut other) = cell.try_borrow() {
                        adopt_clip_chain(chain, &mut other.node, &self.meters);
                    }
                }
            }
            for host in track.lane_hosts.iter_mut().filter(|h| h.is_empty()) {
                for cell in &old.units {
                    if let Some(mut other) = cell.try_borrow()
                        && let Some(old_host) = other
                            .node
                            .lane_hosts
                            .iter_mut()
                            .find(|h| h.id() == host.id() && !h.is_empty())
                    {
                        host.adopt(old_host);
                        // The player that owed its notes their end stays with the old track.
                        host.reset();
                        break;
                    }
                }
            }
            // Inserts moved to another track: search the whole old plan.
            for slot in track.inserts.iter_mut().filter(|s| s.processor.is_none()) {
                for cell in &old.units {
                    let Some(mut other) = cell.try_borrow() else {
                        continue;
                    };
                    if let Some(old_slot) = other
                        .node
                        .inserts
                        .iter_mut()
                        .find(|s| s.id == slot.id && s.processor.is_some())
                    {
                        slot.processor = old_slot.processor.take();
                        slot.guard = old_slot.guard;
                        slot.adopt_dry(old_slot);
                        break;
                    }
                }
            }
        }
        self.adopt_delay_history(old);
    }

    /// Hands the compensation delay history of `old`'s graph to this plan's (the graph keys its
    /// lines by source node, and node ids are stable per track). Real-time safe.
    fn adopt_delay_history(&mut self, old: &mut Self) {
        if let (Some(exec), Some(old_exec)) = (self.exec.as_mut(), old.exec.as_mut()) {
            exec.adopt_history(old_exec);
        }
    }

    /// Song or Pattern mode for this plan (and, through [`adopt`](Self::adopt), the ones that
    /// follow it). Real-time safe.
    pub(crate) fn set_play_mode(&self, mode: crate::transport::PlayMode) {
        self.shared
            .set_song(mode == crate::transport::PlayMode::Song);
    }

    /// Whether the user drags the playhead ([`Command::SetScrubbing`]) for this plan and the
    /// ones that follow it. Real-time safe.
    ///
    /// [`Command::SetScrubbing`]: crate::protocol::Command::SetScrubbing
    pub(crate) fn set_scrubbing(&self, scrubbing: bool) {
        self.shared.set_scrubbing(scrubbing);
    }

    /// Publishes what Pattern mode plays in the next segment (the engine's cursor). Real-time
    /// safe.
    pub(crate) fn set_pattern_position(&self, position: PatternPosition) {
        self.shared.set_pattern(position);
    }

    /// Processes one transport segment and writes the master output (or the render target's
    /// tap) into `out` (its first `segment.frames` frames). Real-time safe.
    pub(crate) fn process_segment(
        &mut self,
        segment: &Segment,
        info: &TransportInfo,
        out: &mut AudioViewMut<'_>,
    ) {
        let frames = (segment.frames as usize)
            .min(self.config.max_frames())
            .min(out.frames());
        let grid = i64::from(self.segment_grid());
        let Some(exec) = self.exec.as_mut() else {
            return;
        };
        if frames == 0 {
            return;
        }
        if segment.discontinuity && !segment.looped {
            // A locate: compensated paths must not replay audio from the old position (a loop
            // wrap keeps it, the tail of the loop end belongs to the mix).
            exec.reset_delays();
        }
        // An automation pass ends at a locate: what it jumped over stays as it was.
        let jumped = segment.discontinuity && !segment.looped;
        for index in &self.write_tracks {
            if let Some(mut unit) = self.units.get(*index).and_then(|cell| cell.try_borrow())
                && let Some(write) = unit.state.lane_write.as_mut()
            {
                write.set_jumped(jumped);
            }
        }
        self.shared.set_segment(segment);
        if self.shared.keeps_heard() {
            let any_solo = self.shared.any_solo();
            for (index, cell) in self.units.iter().enumerate() {
                if let Some(unit) = cell.try_borrow() {
                    self.shared
                        .set_heard(index, unit.node.hearing(any_solo).audible);
                }
            }
        }
        // Modulation: every track that takes part gets the sources as the last cell left them
        // and the clock of this one. Rolling, modulation is evaluated once per cell of the
        // timeline grid (the engine cuts segments on it): a piece that continues a cell a device
        // block cut in two keeps the values the cell started with, so every block size plays
        // the same samples.
        let continues_cell = grid > 0
            && self.mod_cell > 0
            && segment.is_rolling()
            && !segment.discontinuity
            && segment.start.rem_euclid(grid) != 0;
        if !continues_cell {
            close_mod_cell(
                &mut self.mod_cell,
                self.modulation.as_mut(),
                &self.mod_tracks,
                &self.units,
            );
        }
        if let Some(modulation) = self.modulation.as_mut()
            && !continues_cell
        {
            // The external sources (Energy Followers) as they are now.
            modulation.pull_external();
            let clock = modulation.clock(segment.is_rolling(), segment.start, &self.shared.tempo);
            modulation.publish_sources(&clock);
            for index in &self.mod_tracks {
                if let Some(mut unit) = self.units.get(*index).and_then(|cell| cell.try_borrow())
                    && let Some(track) = unit.state.modulation.as_mut()
                {
                    modulation.begin(track, clock);
                }
            }
        }
        let mut outputs = [out.slice_mut(0..frames)];
        let mut io = GraphIo {
            frames: u32::try_from(frames).unwrap_or(u32::MAX),
            audio_in: &[],
            audio_out: &mut outputs,
            events_in: &[],
            events_out: &mut [],
            transport: info,
        };
        exec.process(&mut io);
        // The pattern mixer channels' RMS and VU: one fold of what the players handed in.
        self.pattern_meters
            .fold(&self.meters, frames, self.config.sample_rate);
        for index in &self.write_tracks {
            if let Some(mut unit) = self.units.get(*index).and_then(|cell| cell.try_borrow())
                && let Some(write) = unit.state.lane_write.as_mut()
            {
                write.flush();
            }
        }
        // What the tracks noted in this cell moves the followers and the note envelopes, once
        // the cell is complete (a rolling piece that ends off the grid leaves it open).
        if self.modulation.is_some() {
            self.mod_cell += frames;
            let open = grid > 0
                && segment.is_rolling()
                && (segment.start + i64::try_from(frames).unwrap_or(0)).rem_euclid(grid) != 0;
            if !open {
                close_mod_cell(
                    &mut self.mod_cell,
                    self.modulation.as_mut(),
                    &self.mod_tracks,
                    &self.units,
                );
            }
        }
    }
}

/// The clip, MIDI clip and pattern mixer chains of a track.
fn clip_chains_mut(node: &mut TrackNode) -> impl Iterator<Item = &mut ClipChainRt> {
    node.clips
        .iter_mut()
        .filter_map(|c| c.chain.as_mut())
        .chain(node.midi_chains.iter_mut().map(|c| &mut c.chain))
        .chain(node.pattern_chains.iter_mut().map(|c| &mut c.chain))
}

/// Hands the running processors of the old plan's track `old` to the slots of `chain` that wait
/// for them, with their guard, suspension and dry lines. Real-time safe: moves and swaps only.
fn adopt_clip_chain(chain: &mut ClipChainRt, old: &mut TrackNode, meters: &MeterBank) {
    let ClipChainRt {
        slots,
        dry_delay,
        dry_taken,
        ..
    } = chain;
    for slot in slots.iter_mut().filter(|s| s.processor.is_none()) {
        let Some(old_chain) = clip_chains_mut(old).find(|c| {
            c.slots
                .iter()
                .any(|s| s.id == slot.id && s.processor.is_some())
        }) else {
            continue;
        };
        // The delayed dry signal goes on where the old plan left it: the chain's (with the
        // first running slot found; a line of another length stays behind) and the slot's own.
        if !*dry_taken
            && let (Some(delay), Some(old_delay)) =
                (dry_delay.as_mut(), old_chain.dry_delay.as_mut())
        {
            delay.adopt(old_delay);
            *dry_taken = true;
        }
        let Some(old_slot) = old_chain
            .slots
            .iter_mut()
            .find(|s| s.id == slot.id && s.processor.is_some())
        else {
            continue;
        };
        slot.processor = old_slot.processor.take();
        slot.guard = old_slot.guard;
        // A slot the control side works on stays out of the path (`ClipInsertSuspend`).
        slot.suspended = old_slot.suspended;
        slot.suspend_fade = old_slot.suspend_fade;
        if slot.suspended {
            meters.set_insert_suspended(slot.status, true);
        }
        // A changed amount ramps from the old plan's mix across the first block (legacy steps
        // it per block): from where the old dry path ended, or from fully wet when the old slot
        // had none.
        match (slot.dry.as_mut(), old_slot.dry.as_mut()) {
            (Some(dry), Some(old_dry)) => dry.adopt_with_mix(old_dry),
            (Some(dry), None) => dry.start_from(old_slot.mix),
            _ => {}
        }
        if let (Some(fallback), Some(old_fallback)) =
            (slot.fallback.as_mut(), old_slot.fallback.as_mut())
        {
            fallback.adopt(old_fallback);
        }
        // The switch state its lane set goes on.
        if let (Some(auto), Some(old_auto)) = (slot.auto.as_mut(), old_slot.auto.as_ref()) {
            auto.adopt(old_auto);
        }
    }
}

/// The latency a plug-in reports, at most [`MAX_INSERT_LATENCY`]: a delay line of that length
/// has to be allocated for it. Every place that asks a processor for its latency goes through
/// here.
pub(crate) fn bounded_latency(reported: u32) -> u32 {
    reported.min(MAX_INSERT_LATENCY)
}

/// Publishes what the tracks noted in the open modulation cell (`cell` frames) and moves the
/// free clock over it. Real-time safe.
fn close_mod_cell(
    cell: &mut usize,
    modulation: Option<&mut modulate::PlanModulation>,
    mod_tracks: &[usize],
    units: &[Arc<ExclusiveCell<TrackUnit>>],
) {
    let frames = std::mem::take(cell);
    let Some(modulation) = modulation else {
        return;
    };
    if frames == 0 {
        return;
    }
    for index in mod_tracks {
        if let Some(unit) = units.get(*index).and_then(|cell| cell.try_borrow())
            && let Some(track) = unit.state.modulation.as_ref()
        {
            modulation.publish(track, frames);
        }
    }
    modulation.advance(frames);
}

/// Tail of two processors in series.
fn add_tails(a: Tail, b: Tail) -> Tail {
    match (a, b) {
        (Tail::Infinite, _) | (_, Tail::Infinite) => Tail::Infinite,
        (Tail::None, other) | (other, Tail::None) => other,
        (Tail::Frames(x), Tail::Frames(y)) => Tail::Frames(x.saturating_add(y)),
    }
}

/// The longer of two parallel tails.
fn longer_tail(a: Tail, b: Tail) -> Tail {
    match (a, b) {
        (Tail::Infinite, _) | (_, Tail::Infinite) => Tail::Infinite,
        (Tail::None, other) | (other, Tail::None) => other,
        (Tail::Frames(x), Tail::Frames(y)) => Tail::Frames(x.max(y)),
    }
}

fn sanitize_volume(v: f32) -> f32 {
    if v.is_finite() { v.max(0.0) } else { 1.0 }
}

/// Highest VCA gain the engine applies (+24 dB): nested VCAs add their faders up.
const MAX_VCA_GAIN: f32 = 15.848_932;

/// A dim gain within 0..=1; anything that is no number is the ordinary solo.
fn sanitize_solo_dim(g: f32) -> f32 {
    if g.is_nan() { 0.0 } else { g.clamp(0.0, 1.0) }
}

fn sanitize_vca_gain(g: f32) -> f32 {
    if g.is_nan() {
        1.0
    } else {
        g.clamp(0.0, MAX_VCA_GAIN)
    }
}

fn sanitize_pan(p: f32) -> f32 {
    if p.is_finite() {
        p.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// Compiles [`SessionDesc`]s into [`SessionPlan`]s and remembers which inserts the engine runs,
/// so unchanged inserts are not instantiated again.
///
/// Compile on the main (control) thread: new inserts are created and prepared here, and hosted
/// plugins require that thread (see the threading contract on [`crate::EngineHandle`]).
#[derive(Debug, Default)]
pub struct SessionCompiler {
    live: BTreeSet<InsertId>,
    /// Engine-made processors of deactivated tracks, kept with their state ([`parked`]).
    parked: Arc<ParkedInserts>,
    /// Graph node ids per track and the latency of every insert instantiated so far.
    graph: Mutex<GraphState>,
    pool: PoolChoice,
    /// The modulation of the plan compiled last.
    modulation: Mutex<Option<Arc<ModulationPlan>>>,
    /// The compiled MIDI clips of the plan compiled last.
    midi: Mutex<MidiCache>,
}

/// Which worker pool the plans of a [`SessionCompiler`] run on.
#[derive(Debug, Default)]
enum PoolChoice {
    /// The engine's shared pool for the plan's mode ([`crate::workers::pool_for`]).
    #[default]
    Shared,
    /// What [`SessionCompiler::set_worker_pool`] set (`None`: the calling thread only).
    Set(Option<(Arc<dyn WorkerPool>, ParallelConfig)>),
}

/// The MIDI clips of the plan compiled last, per track. A track whose clips and tempo map did
/// not change gets the same compiled set again (same generation), so the notes it plays go on
/// through the session swap; an edit of one track does not restrike the others.
#[derive(Debug, Default)]
struct MidiCache {
    tempo: Option<TempoMap>,
    tracks: BTreeMap<TrackId, (Vec<MidiClipDesc>, CompiledMidiClips)>,
}

impl MidiCache {
    /// The compiled set of `clips` on `track`: the cached one when nothing changed, else a new
    /// compile (keeping the content revision when only the tempo map changed, so playback
    /// re-chases without CC 120/123). Records the result in `next`.
    fn compile(
        &self,
        next: &mut MidiCache,
        track: TrackId,
        tempo: &TempoMap,
        clips: &[MidiClipDesc],
    ) -> CompiledMidiClips {
        let cached = self
            .tracks
            .get(&track)
            .filter(|(old, _)| old.as_slice() == clips);
        let compiled = match cached {
            Some((_, compiled)) if self.tempo.as_ref() == Some(tempo) => compiled.clone(),
            Some((_, compiled)) => midi_clip::compile_with(
                tempo,
                clips,
                &midi_clip::CompileOptions {
                    content_revision: Some(compiled.content_revision()),
                    ..midi_clip::CompileOptions::default()
                },
            ),
            None => midi_clip::compile(tempo, clips),
        };
        next.tracks
            .insert(track, (clips.to_vec(), compiled.clone()));
        compiled
    }
}

impl SessionCompiler {
    /// A compiler for a fresh engine (no running inserts).
    pub fn new() -> Self {
        Self::default()
    }

    /// Records that `plan_inserts` (from [`SessionPlan::insert_ids`]) now run in the engine.
    /// [`EngineHandle::send_session`](crate::EngineHandle::send_session) calls this after a
    /// successful send.
    pub fn commit(&mut self, plan_inserts: Vec<InsertId>) {
        self.live = plan_inserts.into_iter().collect();
    }

    /// Forgets the running inserts (the next plan instantiates every insert).
    pub fn reset(&mut self) {
        self.live.clear();
    }

    /// The latency of insert `insert` in frames as the delay compensation of the last compiled
    /// plan counts it (what its processor reported after it was prepared, or the last
    /// [`set_insert_latency`](Self::set_insert_latency)), for every kind of insert: built-in
    /// and hosted, on tracks, clip chains and Pattern Mixer chains. `None` for an insert the
    /// last plan did not contain. Control thread (it takes the compiler's graph lock).
    #[must_use]
    pub fn insert_latency(&self, insert: InsertId) -> Option<u32> {
        hyperion_rt::no_alloc::note_blocking_call();
        let graph = self.graph.lock().unwrap_or_else(PoisonError::into_inner);
        graph.latencies.get(&insert).copied()
    }

    /// Tells the compiler that a running insert now reports `frames` of latency (a plug-in
    /// announced a change: a look-ahead setting, a measured hardware loop). The compiler reads
    /// an insert's latency only when it instantiates it, so a running one keeps the old value
    /// until this is called. Returns `true` when the value changed: compile the session again
    /// and send the plan, and the delay compensation follows.
    ///
    /// Has no effect on an insert the compiler has not instantiated (or that was lent again:
    /// a lent instance is asked when it enters a plan).
    pub fn set_insert_latency(&mut self, insert: InsertId, frames: u32) -> bool {
        // Control thread only: it locks the compiler's graph state.
        hyperion_rt::no_alloc::note_blocking_call();
        let frames = bounded_latency(frames);
        let mut graph = self.graph.lock().unwrap_or_else(PoisonError::into_inner);
        match graph.latencies.get_mut(&insert) {
            Some(known) if *known != frames => {
                *known = frames;
                true
            }
            _ => false,
        }
    }

    /// Lets the plans compiled from now on process independent tracks on `pool`'s threads
    /// (`None`: on the calling thread only). The output does not depend on the thread count.
    /// Offline plans ([`ProcessMode::Offline`]) never cut over to inline processing.
    ///
    /// Without this call the plans use the engine's shared pools ([`crate::workers`]): the live
    /// pool for real-time plans, the offline pool for renders.
    pub fn set_worker_pool(&mut self, pool: Option<Arc<dyn WorkerPool>>, config: ParallelConfig) {
        self.pool = PoolChoice::Set(pool.map(|pool| (pool, config)));
    }

    /// The pool and settings plans compiled for `config` run on (`None`: one thread).
    /// Creates the shared pool on first use (spawns threads; control thread).
    fn pool_for(&self, config: &PlanConfig) -> Option<(Arc<dyn WorkerPool>, ParallelConfig)> {
        match &self.pool {
            PoolChoice::Set(set) => set.clone(),
            PoolChoice::Shared => crate::workers::pool_for(config.mode)
                .map(|pool| (pool, ParallelConfig::new(config.sample_rate))),
        }
    }

    /// Worker threads (besides the calling one) the plans compiled for `config` may use: 0 when
    /// they run on one thread.
    #[must_use]
    pub fn worker_count(&self, config: &PlanConfig) -> usize {
        self.pool_for(config)
            .map_or(0, |(pool, _)| pool.num_workers())
    }

    /// Compiles `desc` for an engine with `config`, using `tempo` for every beat → sample
    /// conversion. Opens clip readers, instantiates + prepares inserts the engine does not run
    /// yet and builds the processing graph. Allocates; call off the audio thread.
    ///
    /// # Errors
    /// See [`CompileError`].
    pub fn compile(
        &self,
        desc: &SessionDesc,
        tempo: &TempoMap,
        config: &PlanConfig,
    ) -> Result<Box<SessionPlan>, CompileError> {
        if (tempo.sample_rate() - config.sample_rate).abs() > 1e-6 {
            return Err(CompileError::SampleRateMismatch {
                plan: config.sample_rate,
                tempo_map: tempo.sample_rate(),
            });
        }
        // The engine-made processors of deactivated tracks park when their slots retire.
        let wanted = desc.deactivated_factory_inserts();
        // Frozen tracks play their render in place of their content, deactivated ones nothing.
        let played;
        let desc = if desc.has_stand_ins() {
            played = desc.playing_frozen(tempo);
            &played
        } else {
            desc
        };
        // An insert keyed from a pattern only gets a key bus of its own.
        let keyed = cross::with_key_buses(desc);
        let desc = keyed.as_ref().unwrap_or(desc);
        let index = track_index(desc)?;
        let master = master_index(desc)?;
        // The track Pattern mode plays into: the named source track, else the master.
        let pattern_target = desc.patterns.as_ref().map(|_| {
            desc.pattern_target
                .and_then(|id| index.get(&id).copied())
                .filter(|&i| desc.tracks.get(i).is_some_and(|t| t.kind.is_source()))
                .unwrap_or(master)
        });
        check_insert_ids(desc)?;
        let (mut routes, mut pre_taps) = resolve_routes(desc, &index, master, config.mode)?;
        // The keys and sends between patterns and tracks, with the nodes they need.
        let mut cross = CrossPlan::resolve(
            desc,
            &cross::Scene {
                index: &index,
                master,
                pattern_target,
                tempo,
                max_block: config.max_frames(),
            },
            &mut routes,
            &mut pre_taps,
        );
        let links = cross.links();
        // Auxiliary output taps: each is a route from the instrument's track, fed by a buffer
        // that track fills.
        let mut tap_cells: Vec<TapCell> = Vec::new();
        let mut tap_buses: Vec<(usize, u16)> = Vec::new();
        for (i, track) in desc.tracks.iter().enumerate() {
            let Some(tap) = track.aux_output_tap else {
                continue;
            };
            let source = *index
                .get(&tap.source)
                .ok_or(CompileError::UnknownTrack(tap.source))?;
            if source == i {
                return Err(CompileError::SelfRoute(track.id));
            }
            if source == master {
                return Err(CompileError::RouteFromMaster(tap.source));
            }
            routes.push(ResolvedRoute {
                source,
                destination: i,
                kind: RouteKind::Audio,
                key_bus: 0,
                point: SendPoint::Post,
                gain: 1.0,
                pan: 0.0,
                compensate: true,
                aux_tap: Some(tap_cells.len()),
                lane: None,
                live: None,
            });
            tap_cells.push(tap_cell(config.max_frames()));
            tap_buses.push((source, tap.bus));
        }
        let mut midi_routes = midi_routes(desc, cross.nodes(), &routes, &links);
        // What feeds a pattern on the track that only plays it in Pattern mode never closes a
        // loop: a connection that would is left out there.
        for route in cross.late_routes() {
            let (from, to) = (route.destination, route.source);
            if !reaches(cross.nodes(), from, to, &routes, &midi_routes, &links) {
                routes.push(route);
            }
        }
        // Keys: a tap node fed by the source track before its mute, solo and fader.
        let mut key_cells: Vec<(usize, TapCell)> = Vec::new();
        for route in routes.iter_mut().filter(|r| r.point == SendPoint::Key) {
            let cell = tap_cell(config.max_frames());
            route.aux_tap = Some(tap_cells.len());
            tap_cells.push(Arc::clone(&cell));
            // No instrument bus: the tap is not one of `tap_buses`.
            key_cells.push((route.source, cell));
        }
        let run_order = topological_order(desc, &cross, &routes, &midi_routes, &links)?;
        cross.run_in(&run_order);
        // Send level lanes: the audio routes between their tracks play them, unless the
        // source track's automation is Off.
        let send_lanes: Vec<SendLane> = desc
            .send_lanes
            .iter()
            .filter(|s| !s.lane.is_empty())
            .filter(|s| {
                desc.tracks
                    .iter()
                    .find(|t| t.id == s.source)
                    .is_some_and(|t| t.automation_mode != AutomationMode::Off)
            })
            .map(|s| SendLane {
                source: s.source,
                destination: s.destination,
                lane: s.lane.clone(),
            })
            .collect();
        for route in routes
            .iter_mut()
            .filter(|r| r.kind == RouteKind::Audio && r.aux_tap.is_none())
        {
            let ends = (
                desc.tracks.get(route.source).map(|t| t.id),
                desc.tracks.get(route.destination).map(|t| t.id),
            );
            route.lane = send_lanes
                .iter()
                .position(|s| (Some(s.source), Some(s.destination)) == ends);
        }
        let send_keys: Vec<(TrackId, TrackId)> = send_lanes
            .iter()
            .map(|s| (s.source, s.destination))
            .collect();
        // Live sends: every audio route to a track other than the master can take a new level
        // without a plan ([`TrackChange::SendGain`]); routes between the same two tracks share
        // one cell.
        let mut live_sends: Vec<(TrackId, TrackId)> = Vec::new();
        for route in routes.iter_mut().filter(|r| {
            r.kind == RouteKind::Audio && r.aux_tap.is_none() && r.destination != master
        }) {
            let (Some(source), Some(destination)) = (
                desc.tracks.get(route.source).map(|t| t.id),
                desc.tracks.get(route.destination).map(|t| t.id),
            ) else {
                continue;
            };
            let key = (source, destination);
            route.live = Some(
                live_sends
                    .iter()
                    .position(|k| *k == key)
                    .unwrap_or_else(|| {
                        live_sends.push(key);
                        live_sends.len() - 1
                    }),
            );
        }

        // Compiling locks, allocates and prepares processors: never on an audio thread.
        hyperion_rt::no_alloc::note_blocking_call();
        let mut graph = self.graph.lock().unwrap_or_else(PoisonError::into_inner);
        let mut latencies = BTreeMap::new();
        let mut tails = BTreeMap::new();
        let mut track_tails = Vec::with_capacity(desc.tracks.len());
        let mut next_status = 0usize;
        let mut meter_inserts = Vec::new();
        let max = config.max_frames();
        let ramp = smoothing_frames(config.sample_rate, DEFAULT_SMOOTHING_SECONDS);
        // Modulation, compiled against the plan compiled before this one: when that is the plan
        // the engine runs, sources and controls carry over at the swap.
        let (modulation, modulation_previous) = {
            let mut last = self
                .modulation
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let plan = Arc::new(ModulationPlan::compile(&desc.modulation, last.as_deref()));
            let previous = last.replace(Arc::clone(&plan));
            (plan, previous)
        };
        let modulation = modulate::PlanModulation::new(
            modulation,
            modulation_previous,
            config.sample_rate,
            !desc.modulation.bases.is_empty(),
        )
        .map(|mut modulation| {
            modulation.set_external(desc.modulation.external.clone());
            modulation
        });
        let mut units = Vec::with_capacity(desc.tracks.len());
        let mut midi_cache = self.midi.lock().unwrap_or_else(PoisonError::into_inner);
        let mut next_midi = MidiCache {
            tempo: Some(tempo.clone()),
            tracks: BTreeMap::new(),
        };
        // Inserts that cannot run: their slots stay, switched off, and the session plays.
        let mut skipped: Vec<SkippedInsert> = Vec::new();
        let mut lane_wakes: Vec<Arc<AtomicBool>> = Vec::new();
        let mut specs = Vec::with_capacity(desc.tracks.len());
        for (i, track) in desc.tracks.iter().enumerate() {
            // A render never writes automation: the writing modes play the lanes back.
            let mode = match track.automation_mode {
                mode if mode.writes() && config.mode == ProcessMode::Offline => {
                    AutomationMode::Read
                }
                mode => mode,
            };
            // Off: the track's lanes are not played.
            let lanes_play = mode != AutomationMode::Off;
            let touch_id = crate::automation_write::touch_track(track.id);
            let mut inserts = Vec::with_capacity(track.inserts.len());
            let mut track_latency = 0u32;
            // The insert that sends its MIDI to another track, and the latency up to its output.
            let port_insert = midi_routes
                .iter()
                .find(|route| route.source == i)
                .and_then(|route| route.insert);
            let mut port_latency = 0u32;
            let mut first_latency = 0u32;
            let mut track_tail = Tail::None;
            // The first insert of an instrument track hears an adapted stream (MPE, host
            // pitch, scale): what it sends out does not stand in for the track's MIDI.
            let adapted_first = track.kind == TrackKind::Instrument
                && (track.mpe.is_some()
                    || track.instrument_host.is_some()
                    || track.instrument_pitch_lane.is_some()
                    || track
                        .inserts
                        .first()
                        .is_some_and(|first| track.tunings.iter().any(|t| t.insert == first.id)));
            for insert in &track.inserts {
                let mut home = match &insert.source {
                    InsertSource::Instance(instance) => Some(instance.clone()),
                    InsertSource::Factory(_) => None,
                };
                let mut failed = false;
                let (processor, reported, tail) = if self.live.contains(&insert.id) {
                    (
                        None,
                        graph.latencies.get(&insert.id).copied().unwrap_or(0),
                        graph.tails.get(&insert.id).copied().unwrap_or_default(),
                    )
                } else {
                    let created = new_processor(
                        || match &insert.source {
                            InsertSource::Factory(factory) => {
                                self.parked.lend(insert.id, || factory())
                            }
                            InsertSource::Instance(instance) => instance.take(),
                        },
                        home.as_ref(),
                        &PrepareInfo {
                            sample_rate: config.sample_rate,
                            max_block_frames: config.max_block_frames.max(1),
                            mode: config.mode,
                            layout: insert.layout.clone(),
                        },
                    );
                    match created {
                        Ok(p) => {
                            let reported = bounded_latency(p.latency_frames());
                            let tail = p.tail();
                            (Some(p), reported, tail)
                        }
                        Err(None) => return Err(CompileError::InstanceMissing(insert.id)),
                        Err(Some(reason)) => {
                            skipped.push(SkippedInsert {
                                track: track.id,
                                insert: insert.id,
                                reason,
                            });
                            failed = true;
                            home = None;
                            let inert: Box<dyn Processor> = Box::new(Inert);
                            (Some(inert), 0, Tail::None)
                        }
                    }
                };
                latencies.insert(insert.id, reported);
                tails.insert(insert.id, tail);
                // The instrument of an instrument track has no dry signal to blend with, nor
                // has an instrument further down the chain.
                let later_instrument = (!inserts.is_empty())
                    .then(|| {
                        track
                            .insert_instruments
                            .iter()
                            .find(|i| i.insert == insert.id)
                    })
                    .flatten();
                let instrument = (inserts.is_empty() && track.kind == TrackKind::Instrument)
                    || later_instrument.is_some();
                // A track whose mode writes may write the slot's lanes (keyed by its position).
                let position = i32::try_from(inserts.len()).unwrap_or(i32::MAX);
                let later_instrument = later_instrument.map(|desc| {
                    Box::new(SlotInstrumentRt::new(
                        desc,
                        &track.tunings,
                        config.sample_rate,
                        lanes_play,
                        mode.writes().then_some(position),
                    ))
                });
                let auto = SlotAutomation::new(
                    track
                        .insert_slot_lanes
                        .iter()
                        .find(|l| lanes_play && l.insert == insert.id),
                    !insert.bypass,
                    !instrument,
                    mode.writes().then_some(position),
                );
                // A switch lane keeps the insert in the plan, with its latency: the lane can
                // switch it on while the transport rolls.
                let bypass = failed
                    || (insert.bypass && !auto.as_ref().is_some_and(SlotAutomation::has_switch));
                let auto = auto.filter(|_| !bypass);
                if !bypass {
                    track_tail = add_tails(track_tail, tail);
                }
                let latency = if bypass { 0 } else { reported };
                if inserts.is_empty() {
                    first_latency = latency;
                }
                track_latency = track_latency.saturating_add(latency);
                let sends_port = port_insert == Some(insert.id);
                if sends_port {
                    port_latency = track_latency;
                }
                let mix = sanitize_mix(insert.mix);
                // Parameter lanes the track may write: its mode writes and the control side
                // named the parameter (its index makes the touch key).
                let slot_index = position;
                let writable = |param: ParamId| {
                    if !mode.writes() {
                        return None;
                    }
                    desc.modulation
                        .bases
                        .iter()
                        .find(|b| b.track == touch_id && b.slot == slot_index && b.id == param)
                        .map(|b| parameter_key(slot_index, b.parameter))
                };
                // An automated slot always has its dry path: the lanes move the mix, and a
                // switched-off slot passes the delayed dry signal.
                let has_dry = !bypass && (auto.is_some() || (mix < FULLY_WET && !instrument));
                // A keyed slot hears the track's sidechain bus, aligned with the track's
                // input: the inserts in front delay the main signal, so its key waits as long.
                let key_delay = if insert.layout.aux_inputs().is_empty() {
                    None
                } else {
                    KeyDelay::new(track_latency.saturating_sub(latency), max)
                };
                inserts.push(InsertSlot {
                    id: insert.id,
                    processor,
                    bypass,
                    aux_inputs: insert.layout.aux_inputs().len(),
                    key_bus: track.key_bus(insert.id),
                    key_channels: insert
                        .layout
                        .aux_inputs()
                        .first()
                        .map_or(0, |bus| u32::try_from(bus.channels()).unwrap_or(u32::MAX)),
                    param_lanes: insert
                        .param_lanes
                        .iter()
                        .filter_map(|l| {
                            let key = writable(l.param);
                            if key.is_none() && !(lanes_play && !l.lane.is_empty()) {
                                return None;
                            }
                            // A lane that may be written has room for the points.
                            let mut lane = l.lane.clone();
                            if key.is_some() {
                                lane.reserve_realtime();
                            }
                            Some(ParamLane {
                                param: l.param,
                                steps: l.lane.steps(),
                                lane,
                                last: None,
                                writer: LaneWriter::new(),
                                key,
                            })
                        })
                        .collect(),
                    latency,
                    parked: (home.is_none() && !failed).then(|| Arc::clone(&self.parked)),
                    home,
                    status: next_status,
                    reset: false,
                    suspended: false,
                    suspend_fade: false,
                    guard: InsertGuard::default(),
                    levels: track
                        .insert_levels
                        .iter()
                        .find(|l| l.insert == insert.id)
                        .map(|l| HostLevelsRt::new(l.levels, config.sample_rate)),
                    mix,
                    dry: has_dry
                        .then(|| DryMix::new(2, max, usize::try_from(latency).unwrap_or(0))),
                    // A failing effect falls back to its delayed input (the dry path does
                    // that when there is one); an instrument goes silent.
                    fallback: (!bypass && !has_dry && !instrument)
                        .then(|| DryMix::new(2, max, usize::try_from(latency).unwrap_or(0))),
                    auto,
                    midi_filter: (position > 0)
                        .then(|| midi_filter::MidiChannelFilter::new(insert.midi_channel))
                        .flatten(),
                    passes_midi: insert.midi_out
                        && inserts.len() + 1 < track.inserts.len()
                        && midi_filter::MidiChannelFilter::new(insert.midi_channel).is_none()
                        && (!inserts.is_empty() || !adapted_first)
                        && !later_instrument.as_ref().is_some_and(|i| i.rewrites_midi())
                        && (instrument || !track.tunings.iter().any(|t| t.insert == insert.id)),
                    sends_port,
                    // A slot that plays another track through its MIDI output never sleeps.
                    // An offline render has no deadline to save and must not depend on its
                    // block size: a slot left out stops its free-running modulators (a rotor,
                    // an LFO) for a number of blocks, so it never sleeps there.
                    idle: if instrument || sends_port || config.mode == ProcessMode::Offline {
                        IdleSkip::NEVER
                    } else {
                        insert.idle
                    },
                    tail,
                    quiet_blocks: 0,
                    asleep: false,
                    ring: crate::session::IdleRing::default(),
                    tuning: (!instrument)
                        .then(|| tuning::EffectTuning::find(&track.tunings, insert.id))
                        .flatten(),
                    instrument: later_instrument,
                    key: None,
                    key_fold: key_fold(
                        insert
                            .layout
                            .aux_inputs()
                            .first()
                            .map_or(0, |bus| u32::try_from(bus.channels()).unwrap_or(u32::MAX)),
                        max,
                    ),
                    key_delay,
                });
                meter_inserts.extend(inserts.last().map(InsertSlot::meter_entry));
                next_status += 1;
            }

            // Auxiliary outputs of this track's instrument that other tracks tap. A tapped bus
            // is delayed by the latency of the inserts behind the instrument, so it leaves
            // the track with the track's latency.
            let aux_buses = track
                .inserts
                .first()
                .map_or(&[][..], |insert| insert.layout.aux_outputs());
            let aux_buses = aux_buses.get(..MAX_AUX_OUTPUTS).unwrap_or(aux_buses);
            let taps: Vec<TapOut> = tap_buses
                .iter()
                .zip(&tap_cells)
                .filter(|((source, _), _)| *source == i)
                .map(|((_, bus), cell)| TapOut {
                    bus: usize::from(*bus)
                        .checked_sub(1)
                        .filter(|b| *b < aux_buses.len()),
                    cell: Arc::clone(cell),
                    delay: TapDelay::new(
                        usize::try_from(track_latency.saturating_sub(first_latency)).unwrap_or(0),
                    ),
                })
                .collect();
            let aux_out = (!taps.is_empty()).then(|| AuxOut {
                scratch: aux_buses
                    .iter()
                    .map(|bus| AudioBuffer::new(bus.channels().max(1), max))
                    .collect(),
                taps,
            });

            // Lane instruments: created and prepared here like inserts; a running one stays in
            // the engine and moves to the new plan's host at the swap. Their latency is not
            // compensated (they feed the pattern mixer, not the track's insert chain).
            let mut lane_hosts = Vec::with_capacity(track.lane_instruments.len());
            for lane in &track.lane_instruments {
                let mut home = lane.instance.clone();
                let mut failed_lane = false;
                let (processor, tail) = if self.live.contains(&lane.id) {
                    (None, graph.tails.get(&lane.id).copied().unwrap_or_default())
                } else {
                    let created = new_processor(
                        || match &lane.instance {
                            Some(instance) => instance.take(),
                            None => self.parked.lend(lane.id, || (lane.factory)()),
                        },
                        home.as_ref(),
                        &PrepareInfo {
                            sample_rate: config.sample_rate,
                            max_block_frames: u32::try_from(max).unwrap_or(u32::MAX).max(1),
                            mode: config.mode,
                            layout: lane.layout.clone(),
                        },
                    );
                    match created {
                        Ok(p) => {
                            let tail = p.tail();
                            (Some(p), tail)
                        }
                        Err(None) => return Err(CompileError::InstanceMissing(lane.id)),
                        Err(Some(reason)) => {
                            skipped.push(SkippedInsert {
                                track: track.id,
                                insert: lane.id,
                                reason,
                            });
                            failed_lane = true;
                            home = None;
                            let inert: Box<dyn Processor> = Box::new(Inert);
                            (Some(inert), Tail::None)
                        }
                    }
                };
                latencies.insert(lane.id, 0);
                tails.insert(lane.id, tail);
                track_tail = add_tails(track_tail, tail);
                lane_hosts.push(
                    LaneHost::new(
                        lane.id,
                        lane.generator,
                        processor,
                        lane.gain,
                        config.sample_rate,
                        max,
                    )
                    // A hosted plug-in (a lent instance) runs every block like a track's
                    // instrument (legacy never idles instruments); stock instruments sleep.
                    .keeping_awake(home.is_some())
                    .with_wake({
                        let wake = lane.wake.as_ref().and_then(|source| source());
                        lane_wakes.extend(wake.iter().cloned());
                        wake
                    })
                    .with_mpe(lane.mpe)
                    .with_tuning(tuning::TuningRt::find(&track.tunings, lane.id))
                    .with_parked((home.is_none() && !failed_lane).then(|| Arc::clone(&self.parked)))
                    .with_home(home),
                );
            }

            let mut clips: Vec<ScheduledClip> = if track.kind.is_source() {
                track
                    .audio_clips
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| !c.params.muted)
                    .map(|(index, c)| {
                        let playback =
                            ClipPlayback::from_params(&c.params, &c.source.info(), tempo);
                        ScheduledClip {
                            pitch: track
                                .clip_envelopes
                                .iter()
                                .find(|e| e.clip == index)
                                .and_then(|e| {
                                    ClipPitchWarp::new(
                                        &e.pitch,
                                        c.params.start_beat,
                                        playback.start,
                                        tempo,
                                    )
                                }),
                            envelopes: track
                                .clip_envelopes
                                .iter()
                                .find(|e| e.clip == index)
                                .and_then(|e| {
                                    ClipEnvelopesRt::new(
                                        e,
                                        c.params.start_beat,
                                        playback.start,
                                        tempo,
                                    )
                                }),
                            modulation: ClipModulationRt::new(
                                &c.params.modulation,
                                playback.length,
                                config.sample_rate,
                            ),
                            mod_state: ClipModState::default(),
                            index,
                            chain: None,
                            tempo_follow: c
                                .source
                                .stretch_plan()
                                .is_some_and(|p| p.tempo_follow.is_some())
                                .then_some(c.params.start_beat),
                            playback,
                            reader: c.source.open(),
                            source: Arc::clone(&c.source),
                            carried: false,
                        }
                    })
                    .filter(|c| c.playback.length > 0)
                    .map(|mut c| {
                        // A reader that applies the pitch envelope itself takes it (a
                        // stretched clip); the engine then reads it unbent.
                        if c.pitch.is_some()
                            && let Some(slot) = c.reader.pitch_envelope_slot()
                        {
                            *slot = c.pitch.take().map(Box::new);
                        }
                        c
                    })
                    .collect()
            } else {
                Vec::new()
            };
            // Clip effect chains: their processors are made here like track inserts.
            for chain in track.clip_chains.iter().filter(|c| !c.bypassed) {
                let Some(clip) = clips.iter_mut().find(|c| c.index == chain.clip) else {
                    continue;
                };
                let mut slots = Vec::with_capacity(chain.inserts.len());
                for insert in &chain.inserts {
                    let known = graph.tails.get(&insert.id).copied().unwrap_or_default();
                    let known_latency = graph.latencies.get(&insert.id).copied().unwrap_or(0);
                    let (slot, tail, failed) = chain_slot(
                        insert,
                        &self.live,
                        &self.parked,
                        known,
                        known_latency,
                        config,
                        next_status,
                        lanes_play,
                        chain.slot_lanes.iter().find(|l| l.insert == insert.id),
                    )?;
                    if let Some(reason) = failed {
                        skipped.push(SkippedInsert {
                            track: track.id,
                            insert: insert.id,
                            reason,
                        });
                    }
                    meter_inserts.push(slot.meter_entry());
                    next_status += 1;
                    latencies.insert(insert.id, slot.latency);
                    tails.insert(insert.id, tail);
                    slots.push(slot);
                }
                clip.chain = Some(ClipChainRt::new(
                    slots,
                    chain.mix,
                    chain.input_gain,
                    chain.output_gain,
                    max,
                ));
            }
            clips.sort_by_key(|c| c.playback.start);

            // Insert chains of pattern mixer channels.
            let plays_pattern = pattern_target == Some(i);
            let mut pattern_chains = Vec::new();
            let mut pattern_consoles: Vec<PatternConsoleHost> = Vec::new();
            if (track.kind.is_source() || plays_pattern) && desc.patterns.is_some() {
                for console in &track.pattern_consoles {
                    if usize::from(console.channel) >= crate::pattern::MIXER_CHANNELS
                        || pattern_consoles
                            .iter()
                            .any(|h| h.pattern == console.pattern && h.channel == console.channel)
                    {
                        continue;
                    }
                    pattern_consoles.push(PatternConsoleHost {
                        pattern: console.pattern,
                        channel: console.channel,
                        console: Box::new(ConsoleRt::new(console.console, config.sample_rate)),
                        volume_gate: console
                            .volume_gate
                            .as_ref()
                            .map(|gate| Box::new(VolumeGateRt::new(gate, config.sample_rate))),
                        ran: false,
                        key: {
                            let input = KeyInput::Console(console.pattern, console.channel);
                            let sources: Box<[u8]> = cross.inner_sources(input).into();
                            let external = cross.key(i, input);
                            (!sources.is_empty() || external.is_some()).then(|| {
                                Box::new(pattern_fx::PatternKey::new(sources, external, max))
                            })
                        },
                    });
                }
                for chain in track.pattern_chains.iter().filter(|c| !c.bypassed) {
                    if usize::from(chain.channel) >= crate::pattern::MIXER_CHANNELS
                        || pattern_chains.iter().any(|h: &PatternChainHost| {
                            h.pattern == chain.pattern && h.channel == chain.channel
                        })
                    {
                        continue;
                    }
                    let mut slots = Vec::with_capacity(chain.inserts.len());
                    for insert in &chain.inserts {
                        let known = graph.tails.get(&insert.id).copied().unwrap_or_default();
                        let known_latency = graph.latencies.get(&insert.id).copied().unwrap_or(0);
                        let (mut slot, tail, failed) = chain_slot(
                            insert,
                            &self.live,
                            &self.parked,
                            known,
                            known_latency,
                            config,
                            next_status,
                            lanes_play,
                            chain.slot_lanes.iter().find(|l| l.insert == insert.id),
                        )?;
                        // Host trims and matching around a plug-in slot (on a pattern mixer chain).
                        slot.levels = track
                            .insert_levels
                            .iter()
                            .find(|l| l.insert == insert.id)
                            .map(|l| HostLevelsRt::new(l.levels, config.sample_rate));
                        // A slot with sidechain sources and a key input bus hears them; without the
                        // bus the sources are ignored.
                        let input = KeyInput::Slot(insert.id);
                        let named = chain.keys.iter().find(|(id, _)| *id == insert.id);
                        let more = cross.inner_sources(input);
                        let external = cross.key(i, input);
                        if let Some(key_bus) = insert.layout.aux_inputs().first()
                            && (named.is_some() || !more.is_empty() || external.is_some())
                        {
                            let mut sources: Vec<u8> = named
                                .iter()
                                .flat_map(|(_, sources)| sources.iter())
                                .copied()
                                .filter(|&s| {
                                    (1..crate::pattern::MIXER_CHANNELS).contains(&usize::from(s))
                                        && s != chain.channel
                                })
                                .collect();
                            for &source in more {
                                if !sources.contains(&source) {
                                    sources.push(source);
                                }
                            }
                            if !sources.is_empty() || external.is_some() {
                                slot.aux_inputs = insert.layout.aux_inputs().len();
                                slot.key_channels =
                                    u32::try_from(key_bus.channels()).unwrap_or(u32::MAX);
                                slot.key = Some(Box::new(pattern_fx::PatternKey::new(
                                    sources.into(),
                                    external,
                                    max,
                                )));
                                slot.key_fold = key_fold(slot.key_channels, max);
                            }
                        }
                        if let Some(reason) = failed {
                            skipped.push(SkippedInsert {
                                track: track.id,
                                insert: insert.id,
                                reason,
                            });
                        }
                        meter_inserts.push(slot.meter_entry());
                        next_status += 1;
                        latencies.insert(insert.id, slot.latency);
                        tails.insert(insert.id, tail);
                        slots.push(slot);
                    }
                    pattern_chains.push(PatternChainHost::new(
                        chain.pattern,
                        chain.channel,
                        ClipChainRt::new(
                            slots,
                            chain.mix,
                            chain.input_gain,
                            chain.output_gain,
                            max,
                        ),
                        config.sample_rate,
                    ));
                }
            }

            // Effect chains of MIDI clips, in clip order.
            let mut midi_chains = Vec::new();
            if track.kind == TrackKind::Instrument {
                for chain in track.midi_clip_chains.iter().filter(|c| !c.bypassed) {
                    let Some(clip) = track.midi_clips.get(chain.clip).filter(|c| !c.muted) else {
                        continue;
                    };
                    let mut slots = Vec::with_capacity(chain.inserts.len());
                    for insert in &chain.inserts {
                        let known = graph.tails.get(&insert.id).copied().unwrap_or_default();
                        let known_latency = graph.latencies.get(&insert.id).copied().unwrap_or(0);
                        let (slot, tail, failed) = chain_slot(
                            insert,
                            &self.live,
                            &self.parked,
                            known,
                            known_latency,
                            config,
                            next_status,
                            lanes_play,
                            chain.slot_lanes.iter().find(|l| l.insert == insert.id),
                        )?;
                        if let Some(reason) = failed {
                            skipped.push(SkippedInsert {
                                track: track.id,
                                insert: insert.id,
                                reason,
                            });
                        }
                        meter_inserts.push(slot.meter_entry());
                        next_status += 1;
                        latencies.insert(insert.id, slot.latency);
                        tails.insert(insert.id, tail);
                        slots.push(slot);
                    }
                    let start = tempo.beats_to_samples(clip.start_beats);
                    let end = tempo
                        .beats_to_samples(clip.start_beats + clip.length_beats.max(0.0))
                        .max(start);
                    midi_chains.push(MidiClipChainRt {
                        clip: chain.clip,
                        start,
                        end,
                        chain: ClipChainRt::new(
                            slots,
                            chain.mix,
                            chain.input_gain,
                            chain.output_gain,
                            max,
                        ),
                    });
                }
            }

            let midi = (track.kind == TrackKind::Instrument && !track.midi_clips.is_empty())
                .then(|| midi_cache.compile(&mut next_midi, track.id, tempo, &track.midi_clips));
            let mut pattern_clips: Vec<PatternClipRef> =
                if track.kind.is_source() && desc.patterns.is_some() {
                    track
                        .pattern_clips
                        .iter()
                        .filter(|c| !c.muted)
                        .copied()
                        .collect()
                } else {
                    Vec::new()
                };
            pattern_clips.sort_by(|a, b| a.start_beats.total_cmp(&b.start_beats));
            let has_patterns = !pattern_clips.is_empty() || plays_pattern;
            // Patterns with connections to the rest of the session render in their own nodes.
            let linked = cross.linked_on(i);
            let pattern_parts = cross.runtime_parts(i, &pattern_clips, config.sample_rate, max);
            pattern_clips.retain(|c| {
                usize::from(c.pattern) >= crate::pattern::PATTERN_COUNT
                    || linked & (1u64 << c.pattern) == 0
            });

            let volume = sanitize_volume(track.volume);
            let pan = sanitize_pan(track.pan);
            let mut fader = StereoFader::new(ramp, max);
            fader.jump(volume, pan);
            let vca_gain = sanitize_vca_gain(track.vca_gain);
            let mut vca = LinearSmoother::new(ramp);
            vca.jump(vca_gain);
            // A lane that may be written exists even without points, with room for them.
            let fader_lane = |lane: &Option<AutomationLane>| {
                if mode.writes() {
                    let mut lane = lane.clone().unwrap_or_default();
                    lane.reserve_realtime();
                    Some(lane)
                } else {
                    lane.clone().filter(|l| lanes_play && !l.is_empty())
                }
            };
            let volume_lane = fader_lane(&track.volume_lane);
            let pan_lane = fader_lane(&track.pan_lane);
            // The instrument's host lanes; a track whose mode writes may write them, points or
            // not.
            let host_lane = |lane: &Option<AutomationLane>| {
                if track.kind != TrackKind::Instrument {
                    return None;
                }
                if mode.writes() {
                    lane.clone().map(|mut lane| {
                        lane.reserve_realtime();
                        lane
                    })
                } else {
                    lane.clone().filter(|l| lanes_play && !l.is_empty())
                }
            };
            let host_volume_lane = host_lane(&track.instrument_volume_lane);
            let host_pitch_lane = host_lane(&track.instrument_pitch_lane);
            let vca_lanes: Vec<AutomationLane> = track
                .vca_lanes
                .iter()
                .filter(|l| !l.is_empty())
                .cloned()
                .collect();
            let lane_frames =
                if volume_lane.is_some() || pan_lane.is_some() || !vca_lanes.is_empty() {
                    max
                } else {
                    0
                };

            let chain_capacity = if track.inserts.len() > 1 {
                TRACK_EVENT_CAPACITY
            } else {
                0
            };
            let state = TrackState {
                events: EventBuffer::with_capacity(TRACK_EVENT_CAPACITY),
                insert_events: EventBuffer::with_capacity(TRACK_EVENT_CAPACITY),
                chain_events: EventBuffer::with_capacity(chain_capacity),
                slot_events: EventBuffer::with_capacity(chain_capacity),
                slot_scratch: EventBuffer::with_capacity(
                    if inserts.len() > 1
                        && (track.mpe.is_some()
                            || inserts.iter().any(|s: &InsertSlot| s.instrument.is_some()))
                    {
                        TRACK_EVENT_CAPACITY
                    } else {
                        0
                    },
                ),
                marks_live: (track.kind == TrackKind::Instrument && track.mpe.is_some())
                    || inserts.iter().any(|s: &InsertSlot| {
                        s.instrument.as_ref().is_some_and(|i| i.mpe.is_some())
                    }),
                events_out: EventBuffer::with_capacity(TRACK_EVENT_CAPACITY),
                fader,
                vca,
                dim: LinearSmoother::new(ramp),
                meter: StereoPeakMeter::new(config.sample_rate),
                pre_fader_meter: StereoPeakMeter::new(config.sample_rate),
                rms: [RmsMeter::new(config.sample_rate); 2],
                vu: [RmsMeter::with_time(config.sample_rate, VU_SECONDS); 2],
                short_term: ShortTermLoudness::new(config.sample_rate),
                short_term_listen: 0,
                tap_listen: 0,
                volume_cursor: LaneCursor::new(),
                pan_cursor: LaneCursor::new(),
                vca_cursors: vec![LaneCursor::new(); vca_lanes.len()],
                player: MidiClipPlayer::new(),
                notes_off: false,
                held: held_notes::HeldNotes::default(),
                port_held: held_notes::HeldNotes::default(),
                pattern: has_patterns.then(|| {
                    let mut player = Box::new(PatternPlayer::new(config.sample_rate, max));
                    player.set_patterns_mask(!linked);
                    player
                }),
                parts: pattern_parts,
                patterns_located: false,
                patterns: desc.patterns.clone().filter(|_| has_patterns),
                pattern_events: EventBuffer::with_capacity(if has_patterns {
                    TRACK_EVENT_CAPACITY
                } else {
                    0
                }),
                // Live MIDI reaches the focused track's chain whatever its kind: an effect on an
                // audio or bus track hears
                // it, and its remote mappings follow a controller.
                live: EventBuffer::with_capacity(
                    if track.kind == TrackKind::Instrument || !track.inserts.is_empty() {
                        LIVE_EVENT_CAPACITY
                    } else {
                        0
                    },
                ),
                instrument_host: track
                    .instrument_host
                    .or_else(|| {
                        // Automated controls need the host even at their neutral values.
                        let automated = track.instrument_volume_lane.is_some()
                            || track.instrument_pitch_lane.is_some();
                        automated.then(InstrumentHost::default)
                    })
                    .filter(|_| track.kind == TrackKind::Instrument)
                    .map(|settings| InstrumentHostRt::new(settings, config.sample_rate)),
                tuning: track
                    .inserts
                    .first()
                    .filter(|_| track.kind == TrackKind::Instrument)
                    .and_then(|first| tuning::TuningRt::find(&track.tunings, first.id)),
                remote: {
                    let inserts: Vec<InsertId> = track.inserts.iter().map(|i| i.id).collect();
                    remote::RemoteControl::new(&track.remote_mappings, &inserts, config.sample_rate)
                },
                mpe: track
                    .mpe
                    .filter(|_| track.kind == TrackKind::Instrument)
                    .map(MpeSlotRt::new),
                midi_filter: track
                    .inserts
                    .first()
                    .filter(|insert| !insert.bypass)
                    .and_then(|insert| midi_filter::MidiChannelFilter::new(insert.midi_channel)),
                cue: if config.mode == ProcessMode::Realtime && track.kind != TrackKind::Master {
                    track
                        .cue_sends
                        .iter()
                        .filter_map(|send| CueSendRt::new(send, max))
                        .collect()
                } else {
                    Vec::new()
                },
                // Direct input: the monitored device input and what the Clip Stage plays.
                monitor: AudioBuffer::new(
                    2,
                    if track.input_monitor.is_some() || track.kind.is_source() {
                        max
                    } else {
                        1
                    },
                ),
                monitor_frames: 0,
                renderer: ClipRenderer::new(
                    2,
                    if clips.is_empty() { 0 } else { max },
                    ClipRenderer::DEFAULT_MAX_RATIO,
                ),
                beats: vec![0.0; lane_frames],
                volume_values: vec![0.0; lane_frames],
                pan_values: vec![0.0; lane_frames],
                lane_write: lane_write::LaneWriteRt::new(
                    mode,
                    desc.automation_write.as_ref(),
                    config.sample_rate,
                    inserts
                        .iter()
                        .flat_map(|s| s.param_lanes.iter())
                        .filter(|l| l.key.is_some())
                        .count()
                        + inserts
                            .iter()
                            .filter_map(|s| s.auto.as_ref())
                            .map(SlotAutomation::writable_lanes)
                            .sum::<usize>()
                        + inserts
                            .iter()
                            .filter_map(|s| s.instrument.as_deref())
                            .map(SlotInstrumentRt::writable_lanes)
                            .sum::<usize>()
                        + usize::from(host_volume_lane.is_some())
                        + usize::from(host_pitch_lane.is_some()),
                )
                .map(|write| {
                    // The level lanes of the track's live sends, one per destination.
                    let sends = live_sends
                        .iter()
                        .enumerate()
                        .filter(|(_, (source, _))| *source == track.id)
                        .filter_map(|(index, &(_, destination))| {
                            let stored = routes
                                .iter()
                                .find(|r| r.live == Some(index))
                                .map_or(1.0, |r| r.gain);
                            let lane = send_lanes
                                .iter()
                                .find(|l| l.source == track.id && l.destination == destination)
                                .map(|l| l.lane.clone());
                            lane_write::SendWrite::new(destination, index, stored, lane)
                        })
                        .collect();
                    write.with_sends(sends)
                }),
                modulation: modulation
                    .as_ref()
                    .and_then(|m| modulate::TrackMod::new(m, &desc.modulation, track.id)),
                track_pitch: (!track.track_pitch.is_empty())
                    .then(|| Box::new(TrackPitchRt::new(config.sample_rate))),
            };
            let chain_levels = TrackChainRt::new(
                track.chain_levels,
                &inserts,
                usize::try_from(config.max_block_frames.max(1)).unwrap_or(1),
            );
            let node = TrackNode {
                id: track.id,
                kind: track.kind,
                index: i,
                volume,
                vca_gain,
                vca_lanes,
                pan,
                mute: track.mute,
                solo: track.solo && track.kind.is_source(),
                solo_safe: track.solo_safe,
                no_output: track.no_output,
                solo_dim: sanitize_solo_dim(track.solo_dim),
                midi_offset: midi_offset_frames(track.midi_offset_ms, config.sample_rate),
                hardware_delay: 0,
                hardware_latency: hardware_latency_frames(
                    track.hardware_latency_ms,
                    config.sample_rate,
                ),
                mono: track.mono,
                volume_lane,
                pan_lane,
                inserts,
                midi_send: midi_routes
                    .iter()
                    .find(|route| route.source == i)
                    .and_then(|route| route.insert.is_none().then_some(route.channel)),
                midi_from: midi_routes
                    .iter()
                    .filter(|route| route.destination == i)
                    .filter_map(|route| desc.tracks.get(route.source).map(|t| (t.id, route.insert)))
                    .collect(),
                chain_levels,
                console: track
                    .console
                    .map(|desc| Box::new(ConsoleRt::new(desc, config.sample_rate))),
                volume_gate: track
                    .volume_gate
                    .as_ref()
                    .map(|gate| Box::new(VolumeGateRt::new(gate, config.sample_rate))),
                master_stage: track
                    .master_stage
                    .filter(|_| track.kind == TrackKind::Master)
                    .map(|desc| {
                        Box::new(MasterStageRt::new(
                            desc,
                            config.sample_rate,
                            config.max_block_frames as usize,
                        ))
                    }),
                clips,
                midi,
                midi_fx: track
                    .midi_fx
                    .as_ref()
                    .filter(|_| track.kind == TrackKind::Instrument)
                    .map(|home| {
                        let mut processor = home.take();
                        if let Some(processor) = processor.as_mut() {
                            processor.prepare(config.sample_rate);
                        }
                        MidiFxRt {
                            processor,
                            home: home.clone(),
                        }
                    }),
                midi_chains,
                midi_chain_tail: {
                    let frames = (MIDI_CLIP_CHAIN_TAIL_SECONDS * config.sample_rate).round();
                    #[allow(clippy::cast_possible_truncation, reason = "seconds of audio")]
                    let frames = frames as i64;
                    frames.max(0)
                },
                pattern_clips,
                lane_hosts,
                pattern_chains,
                pattern_consoles,
                plays_pattern,
                aux_out,
                key_out: key_cells
                    .iter()
                    .filter(|(source, _)| *source == i)
                    .map(|(_, cell)| Arc::clone(cell))
                    .collect(),
                input_monitor: track.input_monitor,
                host_volume_lane,
                host_pitch_lane,
                pitch_lanes: (lanes_play && !track.track_pitch.is_empty())
                    .then(|| Box::new(track.track_pitch.clone())),
                pre_tap: pre_taps.get(i).copied().unwrap_or(false),
                offset_in: 0,
                ignore_solo: false,
                forced: false,
                deactivated: track.deactivated,
            };
            // The limiter's lookahead is the master's own latency, behind its inserts.
            let stage_latency = node.master_stage.as_ref().map_or(0, |s| s.latency());
            // Outboard gear on the track is declared like an insert's latency: the
            // graph counts the track's output that much later and delays the other paths.
            let hardware = hardware_latency_frames(track.hardware_latency_ms, config.sample_rate);
            units.push(TrackUnit { node, state });
            let latency = track_latency
                .saturating_add(stage_latency)
                .saturating_add(hardware);
            specs.push((track.id, latency, track.insert_keys.len()));
            // MIDI that goes to another track leaves this one before its inserts, or behind
            // the insert that sends it.
            for route in midi_routes.iter_mut().filter(|route| route.source == i) {
                route.early = latency.saturating_sub(port_latency);
            }
            track_tails.push(track_tail);
        }
        *midi_cache = next_midi;
        drop(midi_cache);

        let mut built = graph
            .build(
                &specs,
                &cross,
                &routes,
                &midi_routes,
                &send_lanes,
                &tap_cells,
                master,
                config.max_block_frames.max(1),
            )
            .map_err(CompileError::Graph)?;
        // External MIDI tracks take the delay their outputs would get at the sum on
        // themselves: declared as their latency, read as an earlier timeline.
        let hardware_delays: Vec<(usize, u32)> = desc
            .tracks
            .iter()
            .enumerate()
            .filter(|(_, track)| track.external_midi && track.kind.is_source())
            .filter_map(|(i, _)| {
                let report = built.plan.latency();
                let out = built.graph.output_latency(report, i);
                let delay = routes
                    .iter()
                    .filter(|r| r.source == i && r.compensate)
                    .map(|r| {
                        built
                            .graph
                            .input_latency(report, r.destination)
                            .saturating_sub(out)
                    })
                    .min()?;
                (delay > 0).then_some((i, delay))
            })
            .collect();
        if !hardware_delays.is_empty() {
            for &(i, delay) in &hardware_delays {
                if let Some(spec) = specs.get_mut(i) {
                    spec.1 = spec.1.saturating_add(delay);
                }
                if let Some(unit) = units.get_mut(i) {
                    unit.node.hardware_delay = i64::from(delay);
                }
            }
            built = graph
                .build(
                    &specs,
                    &cross,
                    &routes,
                    &midi_routes,
                    &send_lanes,
                    &tap_cells,
                    master,
                    config.max_block_frames.max(1),
                )
                .map_err(CompileError::Graph)?;
        }
        graph.latencies = latencies;
        graph.tails = tails;
        // Tail at each track's output: its own inserts after the longest tail feeding it.
        let mut tail_out = vec![Tail::None; cross.nodes()];
        for &t in &run_order {
            let feeding = routes
                .iter()
                .map(|r| (r.source, r.destination))
                .chain(links.iter().copied())
                .filter(|(_, destination)| *destination == t)
                .filter_map(|(source, _)| tail_out.get(source).copied())
                .fold(Tail::None, longer_tail);
            let own = track_tails.get(t).copied().unwrap_or_default();
            if let Some(slot) = tail_out.get_mut(t) {
                *slot = add_tails(feeding, own);
            }
        }
        let tail = tail_out.get(master).copied().unwrap_or_default();
        let order = run_order.into_iter().filter(|&t| t < units.len()).collect();
        drop(graph);
        let mut plan = SessionPlan::from_parts(
            PlanParts {
                config: config.clone(),
                tempo: Box::new(tempo.clone()),
                units,
                order,
                owners: cross.owners(),
                links,
                master: Some(master),
                patterns: desc.patterns.clone(),
                built: Some(built),
                tail,
                cue_mixes: desc.cue_mixes.clone(),
                modulation,
                meter_inserts,
                send_keys,
                live_sends,
            },
            self.pool_for(config).as_ref(),
        );
        plan.skipped = skipped;
        plan.lane_wakes = lane_wakes;
        // Track instruments' editor flags, asked for now that every instrument exists.
        plan.track_wakes = desc
            .tracks
            .iter()
            .flat_map(|track| track.editor_wakes.iter())
            .filter_map(|wake| (wake.0)())
            .collect();
        plan.host_edit_wakes.clone_from(&desc.host_edit_wakes);
        self.parked.set_wanted(wanted);
        Ok(Box::new(plan))
    }
}

fn track_index(desc: &SessionDesc) -> Result<BTreeMap<TrackId, usize>, CompileError> {
    let mut index = BTreeMap::new();
    for (i, track) in desc.tracks.iter().enumerate() {
        if index.insert(track.id, i).is_some() {
            return Err(CompileError::DuplicateTrack(track.id));
        }
    }
    Ok(index)
}

fn master_index(desc: &SessionDesc) -> Result<usize, CompileError> {
    let mut masters = desc
        .tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| t.kind == TrackKind::Master);
    let Some((master, _)) = masters.next() else {
        return Err(CompileError::NoMaster);
    };
    if masters.next().is_some() {
        return Err(CompileError::MultipleMasters);
    }
    Ok(master)
}

fn check_insert_ids(desc: &SessionDesc) -> Result<(), CompileError> {
    let mut seen = BTreeSet::new();
    for insert in desc.tracks.iter().flat_map(|t| t.inserts.iter()) {
        if !seen.insert(insert.id) {
            return Err(CompileError::DuplicateInsert(insert.id));
        }
    }
    for lane in desc.tracks.iter().flat_map(|t| t.lane_instruments.iter()) {
        if !seen.insert(lane.id) {
            return Err(CompileError::DuplicateInsert(lane.id));
        }
    }
    let chain_inserts = desc
        .tracks
        .iter()
        .flat_map(|t| t.clip_chains.iter().chain(t.midi_clip_chains.iter()))
        .flat_map(|c| c.inserts.iter())
        .chain(
            desc.tracks
                .iter()
                .flat_map(|t| t.pattern_chains.iter())
                .flat_map(|c| c.inserts.iter()),
        );
    for insert in chain_inserts {
        if !seen.insert(insert.id) {
            return Err(CompileError::DuplicateInsert(insert.id));
        }
    }
    Ok(())
}

/// The enabled routes in session order (track indices, clamped gains, sidechain averaging),
/// behind them the keys of the inserts with sources of their own, and which tracks need a
/// pre-fader tap.
fn resolve_routes(
    desc: &SessionDesc,
    index: &BTreeMap<TrackId, usize>,
    master: usize,
    mode: ProcessMode,
) -> Result<(Vec<ResolvedRoute>, Vec<bool>), CompileError> {
    let n = desc.tracks.len();
    let mut routes = Vec::with_capacity(desc.routes.len());
    let mut pre_taps = vec![false; n];
    let mut sidechains = vec![0usize; n];
    for route in desc.routes.iter().filter(|r| r.enabled) {
        let source = *index
            .get(&route.source)
            .ok_or(CompileError::UnknownTrack(route.source))?;
        let destination = *index
            .get(&route.destination)
            .ok_or(CompileError::UnknownTrack(route.destination))?;
        if source == destination {
            return Err(CompileError::SelfRoute(route.source));
        }
        if source == master {
            return Err(CompileError::RouteFromMaster(route.source));
        }
        let gain = if route.gain.is_finite() {
            route.gain.clamp(-MAX_ROUTE_GAIN, MAX_ROUTE_GAIN)
        } else {
            0.0
        };
        let pan = if route.pan.is_finite() {
            route.pan
        } else {
            0.0
        };
        routes.push(ResolvedRoute {
            source,
            destination,
            kind: route.kind,
            key_bus: 0,
            point: route.point,
            gain,
            pan,
            // A monitored track's audio skips compensation while playing live (unless the
            // user turned reduced latency monitoring off); sidechains and every offline render
            // stay aligned.
            compensate: !(mode == ProcessMode::Realtime
                && route.kind == RouteKind::Audio
                && desc.reduced_latency_monitoring
                && desc
                    .tracks
                    .get(source)
                    .is_some_and(|t| t.monitor_uncompensated || t.input_monitor.is_some())),
            aux_tap: None,
            lane: None,
            live: None,
        });
        if route.kind == RouteKind::Sidechain
            && let Some(count) = sidechains.get_mut(destination)
        {
            *count += 1;
        }
        if route.point == SendPoint::Pre
            && let Some(flag) = pre_taps.get_mut(source)
        {
            *flag = true;
        }
    }
    // Sidechain inputs are averaged over their sources (legacy).
    for route in routes.iter_mut().filter(|r| r.kind == RouteKind::Sidechain) {
        let count = sidechains.get(route.destination).copied().unwrap_or(1);
        if count > 1 {
            #[allow(clippy::cast_precision_loss, reason = "route counts are tiny")]
            let scale = 1.0 / count as f32;
            route.gain *= scale;
        }
    }
    // Inserts with a key of their own: the average of their sources, on their own bus.
    for (destination, track) in desc.tracks.iter().enumerate() {
        for (at, key) in track.insert_keys.iter().enumerate() {
            let key_bus = at + 1;
            let heard = track.key_bus(key.insert) == key_bus
                && track
                    .inserts
                    .iter()
                    .any(|i| i.id == key.insert && !i.layout.aux_inputs().is_empty());
            if !heard {
                continue;
            }
            #[allow(clippy::cast_precision_loss, reason = "source counts are tiny")]
            let gain = 1.0 / key.sources.len().max(1) as f32;
            for id in &key.sources {
                let source = *index.get(id).ok_or(CompileError::UnknownTrack(*id))?;
                if source == destination {
                    return Err(CompileError::SelfRoute(*id));
                }
                if source == master {
                    return Err(CompileError::RouteFromMaster(*id));
                }
                routes.push(ResolvedRoute {
                    source,
                    destination,
                    kind: RouteKind::Sidechain,
                    key_bus,
                    point: SendPoint::Post,
                    gain,
                    pan: 0.0,
                    compensate: true,
                    aux_tap: None,
                    lane: None,
                    live: None,
                });
            }
        }
    }
    Ok((routes, pre_taps))
}

/// A cross-track MIDI route of a plan ([`TrackDesc::midi_target`], [`TrackDesc::midi_port`]);
/// a track has one at most.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MidiRoute {
    pub(crate) source: usize,
    pub(crate) destination: usize,
    /// The 0-based channel a track's whole MIDI is sent on (not used with an `insert`).
    pub(crate) channel: u8,
    /// The insert whose MIDI output it is; `None`: the track's own MIDI.
    pub(crate) insert: Option<InsertId>,
    /// How many frames before the source track's output the events leave it.
    pub(crate) early: u32,
}

/// The MIDI routes of `desc` that play (see [`TrackDesc::midi_target`] and
/// [`TrackDesc::midi_port`] for the ones left out).
fn midi_routes(
    desc: &SessionDesc,
    nodes: usize,
    routes: &[ResolvedRoute],
    links: &[(usize, usize)],
) -> Vec<MidiRoute> {
    let mut out: Vec<MidiRoute> = Vec::new();
    for (source, track) in desc.tracks.iter().enumerate() {
        let Some(target) = track.midi_target else {
            continue;
        };
        let Some(destination) = desc.tracks.iter().position(|t| t.id == target.track) else {
            continue;
        };
        let instrument = |i: usize| {
            desc.tracks
                .get(i)
                .is_some_and(|t| t.kind == TrackKind::Instrument)
        };
        if destination == source
            || !instrument(source)
            || !instrument(destination)
            || desc.tracks[destination].midi_target.is_some()
            || reaches(nodes, destination, source, routes, &out, links)
        {
            continue;
        }
        out.push(MidiRoute {
            source,
            destination,
            channel: target.nibble(),
            insert: None,
            early: 0,
        });
    }
    // The MIDI outputs of single inserts, behind the whole-track routes.
    for (source, track) in desc.tracks.iter().enumerate() {
        let Some(port) = track.midi_port.filter(|_| track.midi_target.is_none()) else {
            continue;
        };
        // A bypassed insert sends nothing, unless a lane may switch it on.
        let sends = track.inserts.iter().any(|insert| {
            insert.id == port.insert
                && (!insert.bypass
                    || track
                        .insert_slot_lanes
                        .iter()
                        .any(|l| l.insert == insert.id))
        });
        let Some(destination) = desc.tracks.iter().position(|t| {
            t.id == port.track && t.kind == TrackKind::Instrument && t.midi_target.is_none()
        }) else {
            continue;
        };
        if !sends
            || destination == source
            || reaches(nodes, destination, source, routes, &out, links)
        {
            continue;
        }
        out.push(MidiRoute {
            source,
            destination,
            channel: 0,
            insert: Some(port.insert),
            early: 0,
        });
    }
    out
}

/// Whether node `to` is reachable from node `from` over `routes`, `midi` and `links` (`nodes`:
/// the number of tracks and [`CrossPlan`] nodes).
fn reaches(
    nodes: usize,
    from: usize,
    to: usize,
    routes: &[ResolvedRoute],
    midi: &[MidiRoute],
    links: &[(usize, usize)],
) -> bool {
    let mut seen = vec![false; nodes];
    let mut stack = vec![from];
    while let Some(at) = stack.pop() {
        if at == to {
            return true;
        }
        if seen.get(at).copied().unwrap_or(true) {
            continue;
        }
        if let Some(flag) = seen.get_mut(at) {
            *flag = true;
        }
        let next = routes
            .iter()
            .filter(|r| r.source == at)
            .map(|r| r.destination)
            .chain(
                midi.iter()
                    .filter(|r| r.source == at)
                    .map(|r| r.destination),
            )
            .chain(links.iter().filter(|l| l.0 == at).map(|l| l.1));
        stack.extend(next);
    }
    false
}

/// Kahn's algorithm over the tracks and the nodes of `cross`; among ready tracks the one
/// listed first in the session goes first.
fn topological_order(
    desc: &SessionDesc,
    cross: &CrossPlan,
    routes: &[ResolvedRoute],
    midi_routes: &[MidiRoute],
    links: &[(usize, usize)],
) -> Result<Vec<usize>, CompileError> {
    let n = cross.nodes();
    let mut indegree = vec![0usize; n];
    let mut outgoing = vec![Vec::new(); n];
    let edges = routes
        .iter()
        .map(|r| (r.source, r.destination))
        .chain(midi_routes.iter().map(|r| (r.source, r.destination)))
        .chain(links.iter().copied());
    for (source, destination) in edges {
        if let Some(d) = indegree.get_mut(destination) {
            *d += 1;
        }
        if let Some(out) = outgoing.get_mut(source) {
            out.push(destination);
        }
    }
    let mut ready: BinaryHeap<Reverse<usize>> = indegree
        .iter()
        .enumerate()
        .filter(|(_, d)| **d == 0)
        .map(|(i, _)| Reverse(i))
        .collect();
    let mut order = Vec::with_capacity(n);
    while let Some(Reverse(i)) = ready.pop() {
        order.push(i);
        for &d in outgoing.get(i).map_or(&[][..], Vec::as_slice) {
            if let Some(deg) = indegree.get_mut(d) {
                *deg -= 1;
                if *deg == 0 {
                    ready.push(Reverse(d));
                }
            }
        }
    }
    if order.len() < n {
        let owners = cross.owners();
        let mut stuck: Vec<usize> = indegree
            .iter()
            .zip(&owners)
            .filter(|(d, _)| **d > 0)
            .map(|(_, owner)| *owner)
            .collect();
        stuck.sort_unstable();
        stuck.dedup();
        let cycle = stuck
            .into_iter()
            .filter_map(|i| desc.tracks.get(i).map(|t| t.id))
            .collect();
        return Err(CompileError::Cycle(cycle));
    }
    Ok(order)
}
