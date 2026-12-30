//! Modulation: LFO, envelope follower, ADSR, macro and
//! external sources, each assignable with a depth to any automatable control of any track
//! (volume, pan, insert parameters, slot mix, console strip numbers).
//!
//! * The control side describes sources and assignments ([`ModulationDesc`]) and compiles them
//!   into an immutable [`ModulationPlan`]. Compiling against the previous plan records where
//!   each source and target was before, so their running state survives an edit.
//! * The audio side owns a [`ModulationState`]: fixed tables, no allocation, no locks.
//!   Followers and note-gated envelopes are fed by the track that produces them
//!   ([`ModulationState::publish_level`], [`ModulationState::publish_notes`]).
//! * Fader targets are not written back: [`ModulationState::effective_fader`] returns the
//!   values to use for the block. Parameter targets are an overlay: at the start of a block
//!   the unmodulated base is put back ([`ModulationState::begin_block`]) so that automation
//!   and touch detection see the real value, automation runs, then base + modulation is
//!   applied ([`ModulationState::apply_parameters`]). The base is what a project saves
//!   ([`ModulationState::base_of`]), so a plug-in state captured while modulated never drifts.
//!
//! Values are evaluated once per block this module is given, at the block's start position. This
//! module is the logic only; the plan calls it per track and short timeline cell.

use core::f64::consts::TAU;
use core::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use hyperion_core::ParamId;

use crate::console::{ConsoleDesc, ConsoleParam};

/// Most sources a plan keeps.
pub const MAX_SOURCES: usize = 64;
/// Most modulated controls a plan keeps.
pub const MAX_TARGETS: usize = 256;
/// Most assignments a plan keeps.
pub const MAX_CONTRIBUTIONS: usize = 512;
/// A volume depth of 1 moves the fader by this many dB.
pub const VOLUME_RANGE_DB: f32 = 24.0;
/// An envelope follower whose track stopped producing for this long reads 0.
pub const FOLLOWER_STALE_SECONDS: f64 = 0.25;

const EPSILON: f32 = 1.0e-5;

/// LFO waveform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LfoShape {
    /// Sine, starting at 0 and rising.
    #[default]
    Sine,
    /// Triangle, starting at 0 and rising.
    Triangle,
    /// Rising saw, -1 to 1.
    SawUp,
    /// Falling saw, 1 to -1.
    SawDown,
    /// Square: 1 for the first half of the cycle, then -1.
    Square,
    /// A new random value every cycle (the same for the same cycle and source).
    SampleHold,
}

impl LfoShape {
    /// Shape of a stored index (legacy order); out of range clamps.
    pub const fn from_index(index: i64) -> Self {
        match index {
            i64::MIN..=0 => Self::Sine,
            1 => Self::Triangle,
            2 => Self::SawUp,
            3 => Self::SawDown,
            4 => Self::Square,
            _ => Self::SampleHold,
        }
    }
}

/// What gates an ADSR source.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AdsrTrigger {
    /// Retriggered on the beat grid while the transport runs.
    Beat {
        /// Period in beats (`1/16..=32`).
        retrigger_beats: f64,
        /// Fraction of the period the gate is held (`0.01..=1`).
        gate: f32,
    },
    /// Gated by the notes of a track ([`ModulationState::publish_notes`]).
    Notes {
        /// The track whose notes gate the envelope.
        track: i64,
    },
}

/// A modulation source.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SourceKind {
    /// Low frequency oscillator, `-1..=1` (`0..=1` when unipolar).
    Lfo {
        /// Waveform.
        shape: LfoShape,
        /// Follows the beat position (`cycle_beats`) instead of running free (`rate_hz`).
        sync: bool,
        /// Free-running rate (`0.01..=40` Hz).
        rate_hz: f64,
        /// Synced cycle length in beats (`1/64..=64`).
        cycle_beats: f64,
        /// Phase offset in cycles (`0..=1`).
        phase: f64,
        /// Output `0..=1` instead of `-1..=1`.
        unipolar: bool,
    },
    /// Follows the level of a track's pre-fader signal, `0..=1`.
    EnvelopeFollower {
        /// The track it listens to.
        track: i64,
        /// Attack time (`0.1..=2000` ms).
        attack_ms: f32,
        /// Release time (`1..=5000` ms).
        release_ms: f32,
        /// Gain applied to the peak before following (`-24..=36` dB).
        gain_db: f32,
    },
    /// Attack/decay/sustain/release envelope, `0..=1`.
    Adsr {
        /// What gates it.
        trigger: AdsrTrigger,
        /// Attack time (`0..=5000` ms).
        attack_ms: f32,
        /// Decay time (`0..=5000` ms).
        decay_ms: f32,
        /// Sustain level (`0..=1`).
        sustain: f32,
        /// Release time (`0..=10000` ms).
        release_ms: f32,
    },
    /// A knob, `0..=1` ([`ModulationState::set_macro`]).
    Macro {
        /// Value when the plan is compiled.
        value: f32,
    },
    /// A value published from outside the engine graph, e.g. by an Energy Follower plug-in
    /// ([`ModulationState::publish_external`]).
    External {
        /// Identity of the publisher.
        key: u64,
    },
    /// A 16-step sequence synced to the beat, `0..=1`: step `floor(beat / step_beats) % 16`.
    Step {
        /// Level of each step (`0..=1`).
        steps: [f32; STEP_COUNT],
        /// Length of one step in beats (`1/64..=16`).
        step_beats: f64,
    },
    /// A seeded random value, `-1..=1` (`0..=1` when unipolar): a new value each cycle,
    /// held (stepped) or glided into (smooth). The same project position always gives the
    /// same value, so playback and export agree.
    Random {
        /// Follows the beat position (`cycle_beats`) instead of running free (`rate_hz`).
        sync: bool,
        /// Free-running rate of new values (`0.01..=40` Hz).
        rate_hz: f64,
        /// Synced length of one value in beats (`1/64..=64`).
        cycle_beats: f64,
        /// Glide from one value to the next across the cycle instead of jumping.
        smooth: bool,
        /// Output `0..=1` instead of `-1..=1`.
        unipolar: bool,
    },
}

/// Steps of a [`SourceKind::Step`] source.
pub const STEP_COUNT: usize = 16;

/// A source with its identity.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SourceDesc {
    /// Stable id, above 0. Sources keep their running state across plans by id.
    pub id: u32,
    /// What it is.
    pub kind: SourceKind,
}

/// Which control of a track a target is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TargetKind {
    /// The track fader: a depth of 1 is [`VOLUME_RANGE_DB`].
    Volume,
    /// The track pan: a depth of 1 is the full pan range.
    Pan,
    /// A parameter of an insert slot, normalized `0..=1`. The host parameter sentinels of
    /// [`automation`](crate::automation) (`-100` slot mix, ...) are valid.
    Parameter {
        /// Insert slot index.
        slot: i32,
        /// Parameter index or host sentinel.
        parameter: i32,
    },
    /// A number of the track's console strip: a depth of 1 is the value's whole
    /// span ([`ConsoleParam::modulation_range`]). Switches and choices are not targets.
    Console(ConsoleParam),
}

/// A modulated control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TargetDesc {
    /// The track (never 0).
    pub track: i64,
    /// The control.
    pub kind: TargetKind,
}

/// One source routed to one control.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AssignmentDesc {
    /// [`SourceDesc::id`].
    pub source: u32,
    /// The control.
    pub target: TargetDesc,
    /// `-1..=1`.
    pub depth: f32,
    /// Disabled assignments are kept by the project but do nothing.
    pub enabled: bool,
}

/// Where the values of the external sources come from: a table every Energy Follower
/// publishes to (legacy `hyperion::energyfollow` bus). The engine reads each external
/// source's key from it at the start of every segment.
pub trait ExternalValues: Send + Sync {
    /// The current value for `key` (0 when nobody publishes it). Called on the audio thread:
    /// must not allocate, lock or block.
    fn read(&self, key: u64) -> f32;
}

/// An optional [`ExternalValues`] for a [`ModulationDesc`]. Without one, external sources
/// only take what [`Command::PublishModulation`](crate::protocol::Command::PublishModulation)
/// sends. Two readers are equal when they are the same object.
#[derive(Clone, Default)]
pub struct ExternalReader(Option<Arc<dyn ExternalValues>>);

impl ExternalReader {
    /// A reader over `values`.
    #[must_use]
    pub fn new(values: Arc<dyn ExternalValues>) -> Self {
        Self(Some(values))
    }

    /// `true` when there is a table to read.
    #[must_use]
    pub fn is_set(&self) -> bool {
        self.0.is_some()
    }

    pub(crate) fn values(&self) -> Option<&dyn ExternalValues> {
        self.0.as_deref()
    }
}

impl core::fmt::Debug for ExternalReader {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("ExternalReader")
            .field(&if self.is_set() { "set" } else { "none" })
            .finish()
    }
}

impl PartialEq for ExternalReader {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                core::ptr::eq(Arc::as_ptr(a).cast::<()>(), Arc::as_ptr(b).cast::<()>())
            }
            _ => false,
        }
    }
}

/// Everything the control side edits.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModulationDesc {
    /// The sources.
    pub sources: Vec<SourceDesc>,
    /// The assignments.
    pub assignments: Vec<AssignmentDesc>,
    /// The insert parameters the engine keeps a value of: every modulated one (a
    /// parameter target without an entry here is not applied) and every parameter lane a
    /// track whose automation mode writes may write (the entry's index makes the lane's touch
    /// key, [`parameter_key`](crate::automation_modes::parameter_key)); a lane without an
    /// entry is only played.
    pub bases: Vec<ParameterBaseDesc>,
    /// Where the external sources read their values each segment (none: only published
    /// values).
    pub external: ExternalReader,
}

/// An insert parameter as the control side knows it: the plan cannot read a
/// parameter back, so the control side gives its unmodulated value, its index and its event
/// id. Read the value from the plug-in when the parameter is new (a project gives the saved
/// base), from [`ModulationMonitor::base_of`] while it is modulated: the plug-in holds the
/// modulated value then. Later user moves go through
/// [`Command::SetParameterBase`](crate::protocol::Command::SetParameterBase); for a written
/// lane they are the value the lane takes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParameterBaseDesc {
    /// The track ([`TargetDesc::track`]).
    pub track: i64,
    /// Insert slot index.
    pub slot: i32,
    /// Parameter index ([`TargetKind::Parameter`]).
    pub parameter: i32,
    /// The id the insert's processor knows the parameter by.
    pub id: ParamId,
    /// The unmodulated value, normalized `0..=1`; not finite: the entry is ignored.
    pub value: f32,
}

fn clamp_f64(x: f64, lo: f64, hi: f64, fallback: f64) -> f64 {
    if x.is_finite() {
        x.clamp(lo, hi)
    } else {
        fallback
    }
}

fn clamp_f32(x: f32, lo: f32, hi: f32, fallback: f32) -> f32 {
    if x.is_finite() {
        x.clamp(lo, hi)
    } else {
        fallback
    }
}

impl SourceKind {
    /// The source with every setting inside its legacy range; non-finite settings take the
    /// legacy default.
    pub fn sanitized(self) -> Self {
        match self {
            Self::Lfo {
                shape,
                sync,
                rate_hz,
                cycle_beats,
                phase,
                unipolar,
            } => Self::Lfo {
                shape,
                sync,
                rate_hz: clamp_f64(rate_hz, 0.01, 40.0, 1.0),
                cycle_beats: clamp_f64(cycle_beats, 1.0 / 64.0, 64.0, 1.0),
                phase: clamp_f64(phase, 0.0, 1.0, 0.0),
                unipolar,
            },
            Self::EnvelopeFollower {
                track,
                attack_ms,
                release_ms,
                gain_db,
            } => Self::EnvelopeFollower {
                track,
                attack_ms: clamp_f32(attack_ms, 0.1, 2000.0, 10.0),
                release_ms: clamp_f32(release_ms, 1.0, 5000.0, 180.0),
                gain_db: clamp_f32(gain_db, -24.0, 36.0, 0.0),
            },
            Self::Adsr {
                trigger,
                attack_ms,
                decay_ms,
                sustain,
                release_ms,
            } => Self::Adsr {
                trigger: match trigger {
                    AdsrTrigger::Beat {
                        retrigger_beats,
                        gate,
                    } => AdsrTrigger::Beat {
                        retrigger_beats: clamp_f64(retrigger_beats, 1.0 / 16.0, 32.0, 1.0),
                        gate: clamp_f32(gate, 0.01, 1.0, 0.5),
                    },
                    notes @ AdsrTrigger::Notes { .. } => notes,
                },
                attack_ms: clamp_f32(attack_ms, 0.0, 5000.0, 5.0),
                decay_ms: clamp_f32(decay_ms, 0.0, 5000.0, 180.0),
                sustain: clamp_f32(sustain, 0.0, 1.0, 0.6),
                release_ms: clamp_f32(release_ms, 0.0, 10_000.0, 250.0),
            },
            Self::Macro { value } => Self::Macro {
                value: clamp_f32(value, 0.0, 1.0, 0.0),
            },
            external @ Self::External { .. } => external,
            Self::Step { steps, step_beats } => Self::Step {
                steps: steps.map(|v| clamp_f32(v, 0.0, 1.0, 0.0)),
                step_beats: clamp_f64(step_beats, 1.0 / 64.0, 16.0, 0.25),
            },
            Self::Random {
                sync,
                rate_hz,
                cycle_beats,
                smooth,
                unipolar,
            } => Self::Random {
                sync,
                rate_hz: clamp_f64(rate_hz, 0.01, 40.0, 1.0),
                cycle_beats: clamp_f64(cycle_beats, 1.0 / 64.0, 64.0, 1.0),
                smooth,
                unipolar,
            },
        }
    }
}

/// The level of the step that `position` (in steps) falls in; negative positions wrap.
fn step_at(steps: &[f32; STEP_COUNT], position: f64) -> f32 {
    if !position.is_finite() {
        return steps[0];
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let index = position.floor().rem_euclid(STEP_COUNT as f64) as usize;
    steps[index.min(STEP_COUNT - 1)]
}

/// Linear gain of a level in dB.
fn gain_from_db(db: f32) -> f32 {
    10.0f32.powf(db * 0.05)
}

/// The transport position and clocks a block is evaluated at.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModClock {
    /// The transport is playing or an offline render is running.
    pub running: bool,
    /// Beat position of the block start.
    pub beat: f64,
    /// Playhead position of the block start, in seconds.
    pub seconds: f64,
    /// Tempo at the block start.
    pub bpm: f64,
    /// A clock that never stops (stream time in seconds): moves the LFOs while the transport
    /// is stopped and ages the followers.
    pub now: f64,
}

/// A compiled source.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PlanSource {
    id: u32,
    kind: SourceKind,
    /// Linear gain of an envelope follower.
    gain: f32,
    /// Index of the same source in the previous plan.
    previous: Option<u16>,
}

/// A compiled target with its contributions `first..first + count`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PlanTarget {
    desc: TargetDesc,
    first: u16,
    count: u16,
    /// Index of the same control in the previous plan.
    previous: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Contribution {
    source: u16,
    depth: f32,
}

/// A modulated control that the previous plan had and this one dropped: the caller puts the
/// parameter back to its base once the audio side runs the new plan
/// ([`ModulationState::adopt`] reports the bases).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemovedTarget {
    /// The control.
    pub target: TargetDesc,
    /// Its index in the previous plan (and in the previous state's tables).
    pub previous_index: usize,
}

/// An immutable, compiled [`ModulationDesc`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModulationPlan {
    sources: Vec<PlanSource>,
    /// Sorted by track.
    targets: Vec<PlanTarget>,
    contributions: Vec<Contribution>,
    removed: Vec<RemovedTarget>,
}

fn index16(index: usize) -> Option<u16> {
    u16::try_from(index).ok()
}

impl ModulationPlan {
    /// Compiles `desc`. Sources without a positive id and repeated ids are dropped, settings
    /// are clamped ([`SourceKind::sanitized`]); assignments that are disabled, name an unknown
    /// source or track 0 are dropped; depths are clamped to `-1..=1`. Anything beyond
    /// [`MAX_SOURCES`], [`MAX_TARGETS`] or [`MAX_CONTRIBUTIONS`] is dropped.
    ///
    /// `previous` is the plan the audio side runs now: sources (by id) and targets (by
    /// control) found in it keep their state through [`ModulationState::adopt`].
    /// Control thread.
    pub fn compile(desc: &ModulationDesc, previous: Option<&Self>) -> Self {
        let mut sources: Vec<PlanSource> = Vec::new();
        for source in &desc.sources {
            if source.id == 0
                || sources.len() >= MAX_SOURCES
                || sources.iter().any(|s| s.id == source.id)
            {
                continue;
            }
            let kind = source.kind.sanitized();
            sources.push(PlanSource {
                id: source.id,
                kind,
                gain: match kind {
                    SourceKind::EnvelopeFollower { gain_db, .. } => gain_from_db(gain_db),
                    _ => 1.0,
                },
                previous: previous
                    .and_then(|p| p.sources.iter().position(|s| s.id == source.id))
                    .and_then(index16),
            });
        }

        // Group the live assignments by control, tracks in order.
        let mut live: Vec<(TargetDesc, Contribution)> = desc
            .assignments
            .iter()
            .filter(|a| a.enabled && a.target.track != 0)
            .filter(|a| match a.target.kind {
                TargetKind::Console(param) => param.modulation_range().is_some(),
                _ => true,
            })
            .filter_map(|a| {
                let source = sources.iter().position(|s| s.id == a.source)?;
                Some((
                    a.target,
                    Contribution {
                        source: index16(source)?,
                        depth: clamp_f32(a.depth, -1.0, 1.0, 0.0),
                    },
                ))
            })
            .take(MAX_CONTRIBUTIONS)
            .collect();
        live.sort_by_key(|(target, _)| *target);

        let mut targets: Vec<PlanTarget> = Vec::new();
        let mut contributions = Vec::with_capacity(live.len());
        for (desc, contribution) in live {
            let full = targets.len() >= MAX_TARGETS;
            if let Some(last) = targets.last_mut().filter(|last| last.desc == desc) {
                last.count += 1;
            } else if full {
                continue;
            } else {
                targets.push(PlanTarget {
                    desc,
                    first: index16(contributions.len()).unwrap_or(u16::MAX),
                    count: 1,
                    previous: previous
                        .and_then(|p| p.targets.iter().position(|t| t.desc == desc))
                        .and_then(index16),
                });
            }
            contributions.push(contribution);
        }

        let removed = previous.map_or_else(Vec::new, |p| {
            p.targets
                .iter()
                .enumerate()
                .filter(|(_, old)| !targets.iter().any(|t| t.desc == old.desc))
                .map(|(previous_index, old)| RemovedTarget {
                    target: old.desc,
                    previous_index,
                })
                .collect()
        });
        Self {
            sources,
            targets,
            contributions,
            removed,
        }
    }

    /// `true` when nothing is modulated.
    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    /// Number of sources.
    pub fn source_count(&self) -> usize {
        self.sources.len()
    }

    /// The modulated controls, sorted by track; the index is the target's index in the state.
    pub fn targets(&self) -> impl ExactSizeIterator<Item = TargetDesc> + '_ {
        self.targets.iter().map(|t| t.desc)
    }

    /// Index of a modulated control.
    pub fn target_index(&self, target: TargetDesc) -> Option<usize> {
        self.targets.iter().position(|t| t.desc == target)
    }

    /// Index of a source.
    pub fn source_index(&self, id: u32) -> Option<usize> {
        self.sources.iter().position(|s| s.id == id)
    }

    /// The controls the previous plan modulated and this one does not.
    pub fn removed(&self) -> &[RemovedTarget] {
        &self.removed
    }

    /// The targets of a track. Real-time safe (binary search).
    pub fn range_for(&self, track: i64) -> Range<usize> {
        let first = self.targets.partition_point(|t| t.desc.track < track);
        let count = self
            .targets
            .get(first..)
            .map_or(0, |rest| rest.partition_point(|t| t.desc.track == track));
        first..first + count
    }
}

/// Access to the insert parameters of the track being processed.
pub trait ParameterAccess {
    /// Current normalized value, or `None` when the slot or parameter does not exist.
    fn read(&mut self, slot: i32, parameter: i32) -> Option<f32>;
    /// Sets the normalized value and returns what the parameter reads back.
    fn write(&mut self, slot: i32, parameter: i32, value: f32) -> f32;
}

/// Running state of one source (one producer per source).
#[derive(Debug, Clone, Copy, PartialEq)]
struct SourceState {
    /// Follower, note envelope, macro or external output.
    value: f32,
    /// [`ModClock::now`] of the last producer update.
    stamp: f64,
    level: f32,
    stage: Stage,
    release_from: f32,
    /// Held notes, one bit each: the same events may be seen twice.
    held: u128,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Idle,
    Attack,
    Decay,
    Sustain,
    Release,
}

impl SourceState {
    const IDLE: Self = Self {
        value: 0.0,
        stamp: f64::NEG_INFINITY,
        level: 0.0,
        stage: Stage::Idle,
        release_from: 0.0,
        held: 0,
    };
}

/// Running state of one modulated control.
#[derive(Debug, Clone, Copy, PartialEq)]
struct TargetState {
    base: f32,
    last_set: f32,
    readback: f32,
    has_base: bool,
    /// A saved base waiting for the first block the parameter exists in.
    pending_base: Option<f32>,
    display: f32,
    display_base: f32,
    displayed: bool,
}

impl TargetState {
    const IDLE: Self = Self {
        base: 0.0,
        last_set: 0.0,
        readback: 0.0,
        has_base: false,
        pending_base: None,
        display: 0.0,
        display_base: 0.0,
        displayed: false,
    };
}

/// What a modulated control did in the last block it ran, for the UI.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TargetDisplay {
    /// The modulated value in use.
    pub value: f32,
    /// The unmodulated value.
    pub base: f32,
}

/// No display yet (NaN bits in both halves; a published display is finite).
const NO_DISPLAY: u64 = u64::MAX;

/// What the modulated controls of one compiled plan do, lock-free: the unmodulated base and the
/// value in use per target, written by the audio
/// thread every segment, read by the modulation panel and when a project saves the bases of
/// modulated parameters. Get it from
/// [`SessionPlan::modulation_monitor`](crate::SessionPlan::modulation_monitor) before the plan
/// is sent; a plan that continues another starts with the values of that one.
#[derive(Debug)]
pub struct ModulationMonitor {
    plan: Arc<ModulationPlan>,
    cells: Box<[AtomicU64]>,
    /// Per target: how many times it was published (wraps), so a reader can tell a reading
    /// that still moves from one its track left behind when it stopped running.
    published: Box<[AtomicU32]>,
    /// Per source: the f32 bits of its value at the start of the last segment
    /// ([`NO_SOURCE_VALUE`] before the first).
    sources: Box<[AtomicU32]>,
}

/// No source value yet (NaN bits; a published value is finite).
const NO_SOURCE_VALUE: u32 = u32::MAX;

impl ModulationMonitor {
    /// An empty monitor for `plan`. Allocates.
    pub fn new(plan: Arc<ModulationPlan>) -> Self {
        let cells = (0..plan.targets.len())
            .map(|_| AtomicU64::new(NO_DISPLAY))
            .collect();
        let published = (0..plan.targets.len()).map(|_| AtomicU32::new(0)).collect();
        let sources = (0..plan.sources.len())
            .map(|_| AtomicU32::new(NO_SOURCE_VALUE))
            .collect();
        Self {
            plan,
            cells,
            published,
            sources,
        }
    }

    /// The plan whose targets this monitors.
    pub fn plan(&self) -> &Arc<ModulationPlan> {
        &self.plan
    }

    /// What `target` did in its last segment; `None` before its first segment, when the plan
    /// does not modulate it or when it is not applied (a parameter without a base).
    pub fn display(&self, target: TargetDesc) -> Option<TargetDisplay> {
        self.plan
            .target_index(target)
            .and_then(|index| self.display_at(index))
    }

    /// [`display`](Self::display) by target index ([`ModulationPlan::targets`]).
    #[allow(
        clippy::cast_possible_truncation,
        reason = "the two f32 halves of a packed cell"
    )]
    pub fn display_at(&self, index: usize) -> Option<TargetDisplay> {
        let bits = self.cells.get(index)?.load(Ordering::Relaxed);
        (bits != NO_DISPLAY).then(|| TargetDisplay {
            value: f32::from_bits((bits >> 32) as u32),
            base: f32::from_bits(bits as u32),
        })
    }

    /// How many times `target` was published (wrapping): it moves once per segment its track
    /// runs and stands still while the track does not run (stopped clip, muted or idle track),
    /// when [`display`](Self::display) keeps the last reading. A reader that sees it unchanged
    /// for a while knows the reading is stale. `None` when the plan does not modulate
    /// `target`. Starts at 0 for a new target; a target carried over from the previous plan
    /// keeps its count.
    pub fn published(&self, target: TargetDesc) -> Option<u32> {
        self.plan
            .target_index(target)
            .and_then(|index| self.published_at(index))
    }

    /// [`published`](Self::published) by target index ([`ModulationPlan::targets`]).
    pub fn published_at(&self, index: usize) -> Option<u32> {
        self.published
            .get(index)
            .map(|count| count.load(Ordering::Relaxed))
    }

    /// The unmodulated value of `target`: what a project saves for a modulated parameter.
    pub fn base_of(&self, target: TargetDesc) -> Option<f32> {
        self.display(target).map(|d| d.base)
    }

    /// The value of the source `id` the audio side used at the start of its last segment: envelope
    /// followers, note-triggered ADSRs and external
    /// (Energy Follower) sources have no value anywhere else. `None` before the first segment
    /// or when the plan has no such source.
    pub fn source_value(&self, id: u32) -> Option<f32> {
        self.plan
            .source_index(id)
            .and_then(|index| self.source_value_at(index))
    }

    /// [`source_value`](Self::source_value) by source index.
    pub fn source_value_at(&self, index: usize) -> Option<f32> {
        let bits = self.sources.get(index)?.load(Ordering::Relaxed);
        (bits != NO_SOURCE_VALUE).then(|| f32::from_bits(bits))
    }

    /// Stores the value of the source `index`. Real-time safe.
    pub(crate) fn publish_source(&self, index: usize, value: f32) {
        if let Some(cell) = self.sources.get(index)
            && value.is_finite()
        {
            cell.store(value.to_bits(), Ordering::Relaxed);
        }
    }

    /// Stores what the target `index` did. Real-time safe.
    pub(crate) fn publish(&self, index: usize, display: TargetDisplay) {
        if let Some(cell) = self.cells.get(index)
            && display.value.is_finite()
            && display.base.is_finite()
        {
            let bits =
                (u64::from(display.value.to_bits()) << 32) | u64::from(display.base.to_bits());
            cell.store(bits, Ordering::Relaxed);
            if let Some(count) = self.published.get(index) {
                count.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Starts from the values of `old`, the monitor of the plan this one was compiled against
    /// (targets carried over by control). Real-time safe.
    pub(crate) fn adopt(&self, old: &Self) {
        for ((cell, count), target) in self
            .cells
            .iter()
            .zip(self.published.iter())
            .zip(&self.plan.targets)
        {
            let Some(p) = target.previous.map(usize::from) else {
                continue;
            };
            if let Some(previous) = old.cells.get(p) {
                cell.store(previous.load(Ordering::Relaxed), Ordering::Relaxed);
            }
            if let Some(previous) = old.published.get(p) {
                count.store(previous.load(Ordering::Relaxed), Ordering::Relaxed);
            }
        }
        for (cell, source) in self.sources.iter().zip(&self.plan.sources) {
            if let Some(previous) = source
                .previous
                .and_then(|p| old.sources.get(usize::from(p)))
            {
                cell.store(previous.load(Ordering::Relaxed), Ordering::Relaxed);
            }
        }
    }
}

/// The audio side's modulation state: fixed tables indexed like the plan it runs.
#[derive(Debug, Clone, PartialEq)]
pub struct ModulationState {
    sources: Box<[SourceState]>,
    targets: Box<[TargetState]>,
}

impl Default for ModulationState {
    fn default() -> Self {
        Self::new()
    }
}

impl ModulationState {
    /// An idle state with room for any plan. Allocates; build it off the audio thread.
    pub fn new() -> Self {
        Self {
            sources: vec![SourceState::IDLE; MAX_SOURCES].into_boxed_slice(),
            targets: vec![TargetState::IDLE; MAX_TARGETS].into_boxed_slice(),
        }
    }

    /// Prepares this (spare) state for `plan`, taking over from `old`, the state of the plan
    /// `plan` was compiled against: sources and controls that were there keep running, new
    /// ones start idle, macros take the plan's value. Real-time safe; the engine then swaps the
    /// two states together with the plans.
    pub fn adopt(&mut self, plan: &ModulationPlan, old: &Self) {
        for (index, state) in self.sources.iter_mut().enumerate() {
            let source = plan.sources.get(index);
            *state = source
                .and_then(|s| s.previous)
                .and_then(|p| old.sources.get(usize::from(p)))
                .copied()
                .unwrap_or(SourceState::IDLE);
            if let Some(SourceKind::Macro { value }) = source.map(|s| s.kind) {
                state.value = value;
            }
        }
        for (index, state) in self.targets.iter_mut().enumerate() {
            *state = plan
                .targets
                .get(index)
                .and_then(|t| t.previous)
                .and_then(|p| old.targets.get(usize::from(p)))
                .copied()
                .unwrap_or(TargetState::IDLE);
        }
    }

    /// Takes the running sources of `from`, a state of the same plan, and keeps its own
    /// controls. The engine keeps one state per track (tracks run concurrently) next to the
    /// one its producers publish into, and refreshes the track states with this before every
    /// block. Real-time safe.
    pub fn copy_sources_from(&mut self, from: &Self) {
        for (state, source) in self.sources.iter_mut().zip(&*from.sources) {
            *state = *source;
        }
    }

    /// Starts `plan` from scratch (macros take the plan's value). Real-time safe.
    pub fn reset(&mut self, plan: &ModulationPlan) {
        self.sources.fill(SourceState::IDLE);
        self.targets.fill(TargetState::IDLE);
        for (state, source) in self.sources.iter_mut().zip(&plan.sources) {
            if let SourceKind::Macro { value } = source.kind {
                state.value = value;
            }
        }
    }

    /// Moves a macro knob without a new plan. Real-time safe.
    pub fn set_macro(&mut self, plan: &ModulationPlan, source_id: u32, value: f32) {
        let found = plan
            .sources
            .iter()
            .position(|s| s.id == source_id && matches!(s.kind, SourceKind::Macro { .. }));
        if let Some(state) = found.and_then(|i| self.sources.get_mut(i)) {
            state.value = clamp_f32(value, 0.0, 1.0, 0.0);
        }
    }

    /// Publishes the value of the external sources with `key`. Real-time safe.
    pub fn publish_external(&mut self, plan: &ModulationPlan, key: u64, value: f32, now: f64) {
        for (state, source) in self.sources.iter_mut().zip(&plan.sources) {
            if source.kind == (SourceKind::External { key }) {
                state.value = if value.is_finite() { value } else { 0.0 };
                state.stamp = now;
            }
        }
    }

    /// Reads every external source's value from `values`. Real-time safe when `values` is.
    pub fn pull_external(&mut self, plan: &ModulationPlan, values: &dyn ExternalValues, now: f64) {
        for (state, source) in self.sources.iter_mut().zip(&plan.sources) {
            if let SourceKind::External { key } = source.kind {
                let value = values.read(key);
                state.value = if value.is_finite() { value } else { 0.0 };
                state.stamp = now;
            }
        }
    }

    /// A saved base (project load): taken as the unmodulated value on the first block the
    /// parameter exists in. Real-time safe.
    pub fn set_pending_base(&mut self, target_index: usize, base: f32) {
        if let Some(state) = self.targets.get_mut(target_index)
            && base.is_finite()
        {
            state.pending_base = Some(base.clamp(0.0, 1.0));
        }
    }

    /// The unmodulated value of a modulated parameter, for saving and for putting a parameter
    /// back when its modulation is removed. `None` before its first block.
    pub fn base_of(&self, target_index: usize) -> Option<f32> {
        self.targets
            .get(target_index)
            .filter(|t| t.has_base)
            .map(|t| t.base)
    }

    /// What the control did in its last block. `None` before its first block.
    pub fn display(&self, target_index: usize) -> Option<TargetDisplay> {
        self.targets
            .get(target_index)
            .filter(|t| t.displayed)
            .map(|t| TargetDisplay {
                value: t.display,
                base: t.display_base,
            })
    }

    /// Value of the source `index` for a block at `clock`. Real-time safe.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "source values are f32; the legacy code narrows the same way"
    )]
    pub fn source_value(&self, plan: &ModulationPlan, index: usize, clock: &ModClock) -> f32 {
        let Some(source) = plan.sources.get(index) else {
            return 0.0;
        };
        let state = self.sources.get(index).unwrap_or(&SourceState::IDLE);
        let bpm = clock.bpm.max(1.0);
        match source.kind {
            SourceKind::Lfo {
                shape,
                sync,
                rate_hz,
                cycle_beats,
                phase,
                unipolar,
            } => {
                let position = cycle_position(clock, sync, rate_hz, cycle_beats);
                let value = lfo_value(shape, position + phase, source.id);
                if unipolar { (value + 1.0) * 0.5 } else { value }
            }
            SourceKind::Random {
                sync,
                rate_hz,
                cycle_beats,
                smooth,
                unipolar,
            } => {
                let position = cycle_position(clock, sync, rate_hz, cycle_beats);
                let value = random_value(position, smooth, source.id);
                if unipolar { (value + 1.0) * 0.5 } else { value }
            }
            SourceKind::Adsr {
                trigger:
                    AdsrTrigger::Beat {
                        retrigger_beats,
                        gate,
                    },
                attack_ms,
                decay_ms,
                sustain,
                release_ms,
            } => {
                if !clock.running {
                    return 0.0;
                }
                let period = retrigger_beats.max(1.0e-6);
                let in_cycle = fract(clock.beat / period) * period;
                let envelope = Envelope {
                    attack: f64::from(attack_ms) * 0.001,
                    decay: f64::from(decay_ms) * 0.001,
                    sustain: f64::from(sustain),
                    release: f64::from(release_ms) * 0.001,
                };
                envelope.at(in_cycle * 60.0 / bpm, f64::from(gate) * period * 60.0 / bpm) as f32
            }
            SourceKind::Step { steps, step_beats } => {
                let length = step_beats.max(1.0e-6);
                let position = if clock.running {
                    clock.beat / length
                } else {
                    // Stopped: keep stepping on the free clock, like a synced LFO.
                    clock.now * bpm / 60.0 / length
                };
                step_at(&steps, position)
            }
            // A source track that stopped rendering (muted, deleted) decays to 0.
            SourceKind::EnvelopeFollower { .. }
                if clock.now - state.stamp > FOLLOWER_STALE_SECONDS =>
            {
                0.0
            }
            SourceKind::EnvelopeFollower { .. }
            | SourceKind::Adsr { .. }
            | SourceKind::Macro { .. }
            | SourceKind::External { .. } => state.value,
        }
    }

    /// Sum of `depth * source value` over the contributions of the target `index`.
    fn sum_for(&self, plan: &ModulationPlan, target: &PlanTarget, clock: &ModClock) -> f32 {
        let first = usize::from(target.first);
        plan.contributions
            .get(first..first + usize::from(target.count))
            .unwrap_or(&[])
            .iter()
            .map(|c| c.depth * self.source_value(plan, usize::from(c.source), clock))
            .sum()
    }

    /// The fader values to use for this block: `(volume, pan)`. The stored fader stays
    /// unmodulated. Volume moves by `sum * `[`VOLUME_RANGE_DB`] dB (limited to `-96..=24` dB,
    /// result `0..=4`), pan by `sum` (result `-1..=1`). Real-time safe.
    pub fn effective_fader(
        &mut self,
        plan: &ModulationPlan,
        track: i64,
        clock: &ModClock,
        volume: f32,
        pan: f32,
    ) -> (f32, f32) {
        let (mut volume, mut pan) = (volume, pan);
        for index in plan.range_for(track) {
            let Some(target) = plan.targets.get(index) else {
                continue;
            };
            if !matches!(target.desc.kind, TargetKind::Volume | TargetKind::Pan) {
                continue;
            }
            let sum = self.sum_for(plan, target, clock);
            let Some(state) = self.targets.get_mut(index) else {
                continue;
            };
            if target.desc.kind == TargetKind::Volume {
                state.display_base = volume;
                let gain = gain_from_db((sum * VOLUME_RANGE_DB).clamp(-96.0, 24.0));
                volume = (volume * gain).clamp(0.0, 4.0);
                state.display = volume;
            } else {
                state.display_base = pan;
                pan = (pan + sum).clamp(-1.0, 1.0);
                state.display = pan;
            }
            state.displayed = true;
        }
        (volume, pan)
    }

    /// The console settings to use for this block: `base` with each modulated
    /// number moved by `sum` spans ([`ConsoleRange::offset`](crate::console::ConsoleRange::offset)),
    /// written to `out`. The base stays unmodulated; the display holds the number in its own
    /// unit (dB, Hz, ms). Returns `false` (and `out` is `base`) when nothing of the track's
    /// console is modulated. Real-time safe.
    pub fn effective_console(
        &mut self,
        plan: &ModulationPlan,
        track: i64,
        clock: &ModClock,
        base: &ConsoleDesc,
        out: &mut ConsoleDesc,
    ) -> bool {
        *out = *base;
        let mut any = false;
        for index in plan.range_for(track) {
            let Some(target) = plan.targets.get(index) else {
                continue;
            };
            let TargetKind::Console(param) = target.desc.kind else {
                continue;
            };
            let (Some(range), Some(from)) = (param.modulation_range(), base.number(param)) else {
                continue;
            };
            let sum = self.sum_for(plan, target, clock);
            let Some(state) = self.targets.get_mut(index) else {
                continue;
            };
            out.set(param, range.offset(from, sum));
            state.display_base = from;
            state.display = out.number(param).unwrap_or(from);
            state.displayed = true;
            any = true;
        }
        any
    }

    /// Start of a block, before automation: puts the unmodulated base back on the track's
    /// modulated parameters. A parameter that no longer reads what the last block set (nor
    /// what it read back) was moved by the user: that value becomes the base. Real-time safe.
    pub fn begin_block(
        &mut self,
        plan: &ModulationPlan,
        track: i64,
        params: &mut impl ParameterAccess,
    ) {
        for index in plan.range_for(track) {
            let (Some(target), Some(state)) =
                (plan.targets.get(index), self.targets.get_mut(index))
            else {
                continue;
            };
            let TargetKind::Parameter { slot, parameter } = target.desc.kind else {
                continue;
            };
            if !state.has_base {
                continue;
            }
            let Some(live) = params.read(slot, parameter) else {
                state.has_base = false;
                continue;
            };
            if (live - state.last_set).abs() <= EPSILON || (live - state.readback).abs() <= EPSILON
            {
                params.write(slot, parameter, state.base);
            } else {
                state.base = live;
            }
        }
    }

    /// After automation: applies base + modulation (limited to `0..=1`) to the track's
    /// modulated parameters. The base is the value automation left, or a pending saved base.
    /// Real-time safe.
    pub fn apply_parameters(
        &mut self,
        plan: &ModulationPlan,
        track: i64,
        clock: &ModClock,
        params: &mut impl ParameterAccess,
    ) {
        for index in plan.range_for(track) {
            let Some(target) = plan.targets.get(index) else {
                continue;
            };
            let TargetKind::Parameter { slot, parameter } = target.desc.kind else {
                continue;
            };
            let Some(live) = params.read(slot, parameter) else {
                continue;
            };
            let sum = self.sum_for(plan, target, clock);
            let Some(state) = self.targets.get_mut(index) else {
                continue;
            };
            state.base = state.pending_base.take().unwrap_or(live);
            state.has_base = true;
            let value = (state.base + sum).clamp(0.0, 1.0);
            state.last_set = value;
            state.readback = params.write(slot, parameter, value);
            state.display = value;
            state.display_base = state.base;
            state.displayed = true;
        }
    }

    /// Producer: the peak of a track's pre-fader block feeds the envelope followers that
    /// listen to it (one-pole attack/release per block). Real-time safe.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "a 0..=1 smoothing coefficient"
    )]
    pub fn publish_level(
        &mut self,
        plan: &ModulationPlan,
        track: i64,
        peak: f32,
        block_seconds: f64,
        now: f64,
    ) {
        let peak = if peak.is_finite() { peak.abs() } else { 0.0 };
        for (state, source) in self.sources.iter_mut().zip(&plan.sources) {
            let SourceKind::EnvelopeFollower {
                track: followed,
                attack_ms,
                release_ms,
                ..
            } = source.kind
            else {
                continue;
            };
            if followed != track {
                continue;
            }
            let target = (peak * source.gain).clamp(0.0, 1.0);
            let time = f64::from(if target > state.level {
                attack_ms
            } else {
                release_ms
            }) * 0.001;
            let coeff = (-block_seconds / time.max(1.0e-4)).exp() as f32;
            state.level = target + (state.level - target) * coeff;
            state.value = state.level;
            state.stamp = now;
        }
    }

    /// Producer: the notes of a track's block gate its ADSR sources, which then advance by one
    /// block. Notes are counted per pitch, so seeing the same events twice changes nothing.
    /// All-sound-off and all-notes-off (CC 120, 123) release everything. Real-time safe.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "a block duration in seconds as f32, like the legacy code"
    )]
    pub fn publish_notes<'a>(
        &mut self,
        plan: &ModulationPlan,
        track: i64,
        events: impl Iterator<Item = &'a [u8]> + Clone,
        block_seconds: f64,
        now: f64,
    ) {
        for (state, source) in self.sources.iter_mut().zip(&plan.sources) {
            let SourceKind::Adsr {
                trigger: AdsrTrigger::Notes { track: gated },
                attack_ms,
                decay_ms,
                sustain,
                release_ms,
            } = source.kind
            else {
                continue;
            };
            if gated != track {
                continue;
            }
            let was_held = state.held != 0;
            let mut note_on = false;
            for event in events.clone() {
                let &[status, data1, data2, ..] = event else {
                    continue;
                };
                let bit = 1u128 << (data1 & 0x7f);
                match status & 0xf0 {
                    0x90 if data2 > 0 => {
                        state.held |= bit;
                        note_on = true;
                    }
                    0x80 | 0x90 => state.held &= !bit,
                    0xb0 if data1 == 120 || data1 == 123 => state.held = 0,
                    _ => {}
                }
            }
            let held = state.held != 0;
            if note_on && !was_held {
                state.stage = Stage::Attack;
            } else if !held && was_held {
                state.stage = Stage::Release;
                state.release_from = state.level;
            }
            let dt = block_seconds as f32;
            let step = |ms: f32| if ms <= 0.0 { 1.0 } else { dt / (ms * 0.001) };
            match state.stage {
                Stage::Attack => {
                    state.level += step(attack_ms);
                    if state.level >= 1.0 {
                        state.level = 1.0;
                        state.stage = Stage::Decay;
                    }
                }
                Stage::Decay => {
                    state.level -= (1.0 - sustain) * step(decay_ms);
                    if state.level <= sustain {
                        state.level = sustain;
                        state.stage = Stage::Sustain;
                    }
                }
                Stage::Sustain => state.level = sustain,
                Stage::Release => {
                    state.level -= state.release_from * step(release_ms);
                    if state.level <= 0.0 {
                        state.level = 0.0;
                        state.stage = Stage::Idle;
                    }
                }
                Stage::Idle => state.level = 0.0,
            }
            state.value = state.level.clamp(0.0, 1.0);
            state.stamp = now;
        }
    }
}

fn fract(x: f64) -> f64 {
    x - x.floor()
}

/// A random value in `-1..=1` for a cycle of a source: the same cycle always gives the same
/// value (so stored projects sound the same).
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "bit mixing: the cycle wraps into u64, 53 random bits become a 0..1 fraction"
)]
fn hash_noise(cycle: i64, seed: u32) -> f32 {
    const A: u64 = 0x9E37_79B9_7F4A_7C15;
    const B: u64 = 0xBF58_476D_1CE4_E5B9;
    const C: u64 = 0x94D0_49BB_1331_11EB;
    let mut x = (cycle as u64)
        .wrapping_mul(A)
        .wrapping_add(u64::from(seed).wrapping_mul(B));
    x ^= x >> 30;
    x = x.wrapping_mul(B);
    x ^= x >> 27;
    x = x.wrapping_mul(C);
    x ^= x >> 31;
    ((x >> 11) as f64 * (1.0 / 9_007_199_254_740_992.0)) as f32 * 2.0 - 1.0
}

/// LFO output at `position` cycles.
#[allow(
    clippy::cast_possible_truncation,
    reason = "waveform values in -1..=1; the cycle number saturates"
)]
fn lfo_value(shape: LfoShape, position: f64, seed: u32) -> f32 {
    if !position.is_finite() {
        return 0.0;
    }
    let p = fract(position);
    match shape {
        LfoShape::Sine => (p * TAU).sin() as f32,
        LfoShape::Triangle => {
            (if p < 0.25 {
                p * 4.0
            } else if p < 0.75 {
                2.0 - p * 4.0
            } else {
                p * 4.0 - 4.0
            }) as f32
        }
        LfoShape::SawUp => (p * 2.0 - 1.0) as f32,
        LfoShape::SawDown => (1.0 - p * 2.0) as f32,
        LfoShape::Square => {
            if p < 0.5 {
                1.0
            } else {
                -1.0
            }
        }
        LfoShape::SampleHold => hash_noise(position.floor() as i64, seed),
    }
}

/// Position in cycles of a cycling source: the beat (synced) or the song time (free) while
/// the transport runs, the free clock while stopped (sound design while stopped).
fn cycle_position(clock: &ModClock, sync: bool, rate_hz: f64, cycle_beats: f64) -> f64 {
    let cycle = cycle_beats.max(1.0e-6);
    match (clock.running, sync) {
        (true, true) => clock.beat / cycle,
        (true, false) => clock.seconds * rate_hz,
        (false, true) => clock.now * clock.bpm.max(1.0) / 60.0 / cycle,
        (false, false) => clock.now * rate_hz,
    }
}

/// Seed salt of a [`SourceKind::Random`], so it never repeats a sample-and-hold LFO of the
/// same id.
const RANDOM_SALT: u32 = 0x52_4E_44_31;

/// Random source output at `position` cycles: the cycle's value, or a cosine glide from it
/// to the next cycle's value.
#[allow(
    clippy::cast_possible_truncation,
    reason = "the cycle number saturates; the glide weight is in 0..=1"
)]
fn random_value(position: f64, smooth: bool, id: u32) -> f32 {
    if !position.is_finite() {
        return 0.0;
    }
    let seed = id ^ RANDOM_SALT;
    let cycle = position.floor() as i64;
    let here = hash_noise(cycle, seed);
    if !smooth {
        return here;
    }
    let next = hash_noise(cycle.wrapping_add(1), seed);
    let weight = ((1.0 - (fract(position) * std::f64::consts::PI).cos()) * 0.5) as f32;
    here + (next - here) * weight
}

/// A beat-triggered envelope; times in seconds.
struct Envelope {
    attack: f64,
    decay: f64,
    sustain: f64,
    release: f64,
}

impl Envelope {
    /// Level while the gate is held, `t` seconds after the trigger.
    fn held(&self, t: f64) -> f64 {
        if t < self.attack {
            if self.attack > 0.0 {
                t / self.attack
            } else {
                1.0
            }
        } else if t < self.attack + self.decay {
            if self.decay > 0.0 {
                1.0 - (1.0 - self.sustain) * (t - self.attack) / self.decay
            } else {
                self.sustain
            }
        } else {
            self.sustain
        }
    }

    /// Level `seconds` after a trigger whose gate is held for `gate` seconds.
    fn at(&self, seconds: f64, gate: f64) -> f64 {
        if seconds < gate {
            return self.held(seconds);
        }
        let t = seconds - gate;
        if t >= self.release || self.release <= 0.0 {
            0.0
        } else {
            self.held(gate) * (1.0 - t / self.release)
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::float_cmp,
    reason = "values that are stored or computed exactly are compared exactly"
)]
mod tests {
    use super::*;

    const TRACK: i64 = 5;

    fn clock(running: bool, beat: f64) -> ModClock {
        ModClock {
            running,
            beat,
            seconds: beat * 0.5,
            bpm: 120.0,
            now: 100.0 + beat * 0.5,
        }
    }

    fn lfo(shape: LfoShape) -> SourceKind {
        SourceKind::Lfo {
            shape,
            sync: true,
            rate_hz: 1.0,
            cycle_beats: 4.0,
            phase: 0.0,
            unipolar: false,
        }
    }

    fn assign(source: u32, track: i64, kind: TargetKind, depth: f32) -> AssignmentDesc {
        AssignmentDesc {
            source,
            target: TargetDesc { track, kind },
            depth,
            enabled: true,
        }
    }

    fn plan_of(sources: &[(u32, SourceKind)], assignments: &[AssignmentDesc]) -> ModulationPlan {
        ModulationPlan::compile(
            &ModulationDesc {
                sources: sources
                    .iter()
                    .map(|(id, kind)| SourceDesc {
                        id: *id,
                        kind: *kind,
                    })
                    .collect(),
                assignments: assignments.to_vec(),
                bases: Vec::new(),
                external: Default::default(),
            },
            None,
        )
    }

    #[test]
    fn the_publish_counter_moves_only_while_the_track_runs_and_survives_a_rebuild() {
        let desc = ModulationDesc {
            sources: vec![SourceDesc {
                id: 1,
                kind: lfo(LfoShape::Sine),
            }],
            assignments: vec![assign(1, TRACK, TargetKind::Volume, 0.5)],
            bases: Vec::new(),
            external: Default::default(),
        };
        let volume = TargetDesc {
            track: TRACK,
            kind: TargetKind::Volume,
        };
        let pan = TargetDesc {
            track: TRACK,
            kind: TargetKind::Pan,
        };
        let first = Arc::new(ModulationPlan::compile(&desc, None));
        let monitor = ModulationMonitor::new(Arc::clone(&first));
        assert_eq!(monitor.published(volume), Some(0));
        assert_eq!(monitor.published(pan), None);
        let index = first.target_index(volume).unwrap_or(usize::MAX);
        let shown = TargetDisplay {
            value: 0.4,
            base: 0.5,
        };
        // Three segments the track runs: three publishes.
        for _ in 0..3 {
            monitor.publish(index, shown);
        }
        assert_eq!(monitor.published(volume), Some(3));
        // The track stops running: no publish, the reading stays and the counter stands still.
        assert_eq!(monitor.display(volume), Some(shown));
        assert_eq!(monitor.published(volume), Some(3));
        // A reading that is not a number is not published and not counted.
        monitor.publish(
            index,
            TargetDisplay {
                value: f32::NAN,
                base: 0.5,
            },
        );
        assert_eq!(monitor.published_at(index), Some(3));
        // A rebuild carries the count of a target that stays.
        let second = Arc::new(ModulationPlan::compile(&desc, Some(&first)));
        let next = ModulationMonitor::new(Arc::clone(&second));
        next.adopt(&monitor);
        assert_eq!(next.published(volume), Some(3));
        assert_eq!(next.display(volume), Some(shown));
    }

    fn started(plan: &ModulationPlan) -> ModulationState {
        let mut state = ModulationState::new();
        state.reset(plan);
        state
    }

    /// One slot with four parameters; parameter 3 reads back in steps of 0.25.
    struct Params {
        values: [f32; 4],
        writes: usize,
    }

    impl ParameterAccess for Params {
        fn read(&mut self, slot: i32, parameter: i32) -> Option<f32> {
            (slot == 0)
                .then(|| usize::try_from(parameter).ok())
                .flatten()
                .and_then(|p| self.values.get(p).copied())
        }

        fn write(&mut self, slot: i32, parameter: i32, value: f32) -> f32 {
            self.writes += 1;
            let Some(cell) = (slot == 0)
                .then(|| usize::try_from(parameter).ok())
                .flatten()
                .and_then(|p| self.values.get_mut(p))
            else {
                return value;
            };
            *cell = if parameter == 3 {
                (value * 4.0).round() / 4.0
            } else {
                value
            };
            *cell
        }
    }

    const P0: TargetKind = TargetKind::Parameter {
        slot: 0,
        parameter: 0,
    };

    #[test]
    fn lfo_shapes_follow_the_beat() {
        let cases = [
            (LfoShape::Sine, [0.0, 1.0, 0.0, -1.0]),
            (LfoShape::Triangle, [0.0, 1.0, 0.0, -1.0]),
            (LfoShape::SawUp, [-1.0, -0.5, 0.0, 0.5]),
            (LfoShape::SawDown, [1.0, 0.5, 0.0, -0.5]),
            (LfoShape::Square, [1.0, 1.0, -1.0, -1.0]),
        ];
        for (shape, expected) in cases {
            let plan = plan_of(&[(1, lfo(shape))], &[]);
            let state = started(&plan);
            // A four beat cycle: one quarter of it per beat.
            for (beat, want) in [0.0, 1.0, 2.0, 3.0].into_iter().zip(expected) {
                let got = state.source_value(&plan, 0, &clock(true, beat));
                assert!((got - want).abs() < 1e-6, "{shape:?} at {beat}: {got}");
            }
        }
        assert_eq!(LfoShape::from_index(4), LfoShape::Square);
        assert_eq!(LfoShape::from_index(99), LfoShape::SampleHold);
        assert_eq!(LfoShape::from_index(-3), LfoShape::Sine);
    }

    #[test]
    fn a_step_source_plays_its_sixteen_steps_on_the_beat() {
        let mut steps = [0.0_f32; STEP_COUNT];
        for (i, step) in steps.iter_mut().enumerate() {
            *step = f32::from(u8::try_from(i).unwrap_or(0)) / 15.0;
        }
        let quarter = SourceKind::Step {
            steps,
            step_beats: 0.25,
        };
        let wild = SourceKind::Step {
            steps: [
                2.0,
                -1.0,
                f32::NAN,
                0.5,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
            ],
            step_beats: f64::NAN,
        };
        let plan = plan_of(&[(1, quarter), (2, wild)], &[]);
        let state = started(&plan);
        let at = |beat| clock(true, beat);
        // A quarter beat per step: beat 1 is step 4, beat 3.9 is step 15, beat 4 wraps to 0.
        for (beat, step) in [
            (0.0, 0),
            (0.2, 0),
            (0.25, 1),
            (1.0, 4),
            (3.9, 15),
            (4.0, 0),
            (5.5, 6),
        ] {
            let got = state.source_value(&plan, 0, &at(beat));
            assert_eq!(got, steps[step], "beat {beat}");
        }
        // Before the song start the pattern wraps backwards.
        assert_eq!(state.source_value(&plan, 0, &at(-0.25)), steps[15]);
        // Stopped: the free clock steps at the current tempo (1 s at 120 bpm is 2 beats = step 8).
        let stopped = ModClock {
            running: false,
            now: 1.0,
            ..at(0.0)
        };
        assert_eq!(state.source_value(&plan, 0, &stopped), steps[8]);
        // Out-of-range steps clamp to 0..1, a bad length takes the default quarter beat.
        assert_eq!(
            plan.sources[1].kind,
            SourceKind::Step {
                steps: [
                    1.0, 0.0, 0.0, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0
                ],
                step_beats: 0.25,
            }
        );
        assert_eq!(state.source_value(&plan, 1, &at(0.0)), 1.0);
        assert_eq!(state.source_value(&plan, 1, &at(0.75)), 0.5);
        assert_eq!(state.source_value(&plan, 1, &at(3.75)), 1.0);
        let long = SourceKind::Step {
            steps,
            step_beats: 99.0,
        }
        .sanitized();
        assert!(matches!(long, SourceKind::Step { step_beats, .. } if step_beats == 16.0));
        // A value through an assignment: depth 0.5 on volume at step 4 (4/15).
        let plan = plan_of(
            &[(1, quarter)],
            &[assign(1, TRACK, TargetKind::Volume, 0.5)],
        );
        let mut state = started(&plan);
        let (volume, _) = state.effective_fader(&plan, TRACK, &at(1.0), 1.0, 0.0);
        let want = 10.0_f32.powf(0.5 * (4.0 / 15.0) * VOLUME_RANGE_DB / 20.0);
        assert!((volume - want).abs() < 1e-4, "{volume} vs {want}");
    }

    #[test]
    fn lfo_phase_unipolar_free_rate_and_stopped_clock() {
        let kind = |sync, phase, unipolar| SourceKind::Lfo {
            shape: LfoShape::SawUp,
            sync,
            rate_hz: 2.0,
            cycle_beats: 4.0,
            phase,
            unipolar,
        };
        let plan = plan_of(
            &[
                (1, kind(true, 0.25, false)),
                (2, kind(true, 0.0, true)),
                (3, kind(false, 0.0, false)),
            ],
            &[],
        );
        let state = started(&plan);
        let at = clock(true, 1.0);
        // A quarter cycle of phase on top of a quarter cycle of position.
        assert!((state.source_value(&plan, 0, &at) - 0.0).abs() < 1e-6);
        assert!((state.source_value(&plan, 1, &at) - 0.25).abs() < 1e-6);
        // Free: 2 Hz at 0.5 s is a whole cycle; 0.625 s is a quarter into the next.
        assert!((state.source_value(&plan, 2, &at) + 1.0).abs() < 1e-6);
        let later = ModClock {
            seconds: 0.625,
            ..at
        };
        assert!((state.source_value(&plan, 2, &later) + 0.5).abs() < 1e-6);
        // Stopped: the free clock drives it (synced: beats at the current tempo).
        let stopped = ModClock {
            running: false,
            now: 1.0,
            ..at
        };
        assert!((state.source_value(&plan, 2, &stopped) + 1.0).abs() < 1e-6);
        // 1 s at 120 bpm is 2 beats, half a 4 beat cycle.
        assert!((state.source_value(&plan, 1, &stopped) - 0.5).abs() < 1e-6);
        assert_eq!(state.source_value(&plan, 9, &at), 0.0);
    }

    #[test]
    fn sample_and_hold_changes_once_per_cycle_and_differs_per_source() {
        let plan = plan_of(
            &[
                (1, lfo(LfoShape::SampleHold)),
                (2, lfo(LfoShape::SampleHold)),
            ],
            &[],
        );
        let state = started(&plan);
        let value = |index, beat| state.source_value(&plan, index, &clock(true, beat));
        assert_eq!(value(0, 0.0), value(0, 3.9));
        assert_ne!(value(0, 3.9), value(0, 4.1));
        assert_ne!(value(0, 0.0), value(1, 0.0));
        let mut seen = Vec::new();
        for cycle in 0..200 {
            let v = value(0, f64::from(cycle) * 4.0 + 1.0);
            assert!((-1.0..=1.0).contains(&v));
            seen.push(v);
        }
        let mean = seen.iter().sum::<f32>() / 200.0;
        assert!(mean.abs() < 0.2, "{mean}");
        assert_eq!(hash_noise(-7, 3), hash_noise(-7, 3));
    }

    fn random(sync: bool, smooth: bool, unipolar: bool) -> SourceKind {
        SourceKind::Random {
            sync,
            rate_hz: 2.0,
            cycle_beats: 1.0,
            smooth,
            unipolar,
        }
    }

    #[test]
    fn a_random_source_holds_or_glides_one_seeded_value_per_cycle() {
        let plan = plan_of(
            &[
                (1, random(true, false, false)),
                (1, random(true, true, false)),
                (2, random(true, true, false)),
                (3, random(true, false, true)),
                (4, random(false, false, false)),
                (5, lfo(LfoShape::SampleHold)),
            ],
            &[],
        );
        // The repeated id is dropped: index 1 is source 2 (smooth).
        assert_eq!(plan.sources.len(), 5);
        let state = started(&plan);
        let value = |index, beat| state.source_value(&plan, index, &clock(true, beat));
        // Stepped: one value through the beat, a new one on the next.
        assert_eq!(value(0, 2.0), value(0, 2.99));
        assert_ne!(value(0, 2.99), value(0, 3.0));
        // Smooth: starts at its cycle's value, glides into the next cycle's value.
        let smooth_at = |beat: f64| random_value(beat, true, 2);
        assert_eq!(smooth_at(3.0), random_value(3.0, false, 2));
        assert!((smooth_at(3.999_999) - random_value(4.0, false, 2)).abs() < 1e-4);
        assert_eq!(value(1, 3.5), smooth_at(3.5));
        let mut widest = 0.0_f32;
        let mut seen: Vec<f32> = Vec::new();
        for i in 0..4000 {
            let beat = f64::from(i) * 0.005;
            let v = value(1, beat);
            let s = value(2, beat);
            assert!(
                (-1.0..=1.0).contains(&v) && (0.0..=1.0).contains(&s),
                "{v} {s}"
            );
            if let Some(last) = seen.last() {
                widest = widest.max((v - last).abs());
            }
            seen.push(v);
        }
        assert!(widest < 0.02, "a glide never jumps: {widest}");
        let mean = seen.iter().sum::<f32>() / 4000.0;
        assert!(mean.abs() < 0.2, "{mean}");
        // Free: 2 Hz is a new value every half second of song time.
        let free = |seconds| {
            state.source_value(
                &plan,
                3,
                &ModClock {
                    seconds,
                    ..clock(true, 0.0)
                },
            )
        };
        assert_eq!(free(0.0), free(0.49));
        assert_ne!(free(0.49), free(0.5));
        // Seeded apart from a sample-and-hold LFO of the same id.
        let lfo_plan = plan_of(&[(1, lfo(LfoShape::SampleHold))], &[]);
        let lfo_state = started(&lfo_plan);
        assert_ne!(
            value(0, 0.0),
            lfo_state.source_value(&lfo_plan, 0, &clock(true, 0.0))
        );
        // A position that is not a number is silent; settings are clamped.
        assert_eq!(random_value(f64::NAN, true, 1), 0.0);
        assert_eq!(
            SourceKind::Random {
                sync: false,
                rate_hz: f64::INFINITY,
                cycle_beats: 0.0,
                smooth: true,
                unipolar: false,
            }
            .sanitized(),
            SourceKind::Random {
                sync: false,
                rate_hz: 1.0,
                cycle_beats: 1.0 / 64.0,
                smooth: true,
                unipolar: false,
            }
        );
    }

    #[test]
    fn beat_triggered_adsr_runs_only_with_the_transport() {
        let kind = SourceKind::Adsr {
            trigger: AdsrTrigger::Beat {
                retrigger_beats: 2.0,
                gate: 0.5,
            },
            attack_ms: 100.0,
            decay_ms: 100.0,
            sustain: 0.5,
            release_ms: 200.0,
        };
        let plan = plan_of(&[(1, kind)], &[]);
        let state = started(&plan);
        // 120 bpm: a beat is 0.5 s; the period is 1 s, the gate 0.5 s.
        let at = |seconds: f64| state.source_value(&plan, 0, &clock(true, seconds * 2.0));
        assert!((at(0.05) - 0.5).abs() < 1e-6);
        assert!((at(0.1) - 1.0).abs() < 1e-6);
        assert!((at(0.15) - 0.75).abs() < 1e-6);
        assert!((at(0.3) - 0.5).abs() < 1e-6);
        assert!((at(0.6) - 0.25).abs() < 1e-6);
        assert_eq!(at(0.8), 0.0);
        // The next period starts over.
        assert!((at(1.05) - 0.5).abs() < 1e-6);
        assert_eq!(state.source_value(&plan, 0, &clock(false, 0.2)), 0.0);
    }

    #[test]
    fn envelope_follower_attacks_releases_and_goes_stale() {
        let kind = SourceKind::EnvelopeFollower {
            track: TRACK,
            attack_ms: 10.0,
            release_ms: 100.0,
            gain_db: 6.0,
        };
        let plan = plan_of(&[(1, kind)], &[]);
        let mut state = started(&plan);
        let block = 0.005;
        let mut now = 0.0;
        // Never fed: 0.
        assert_eq!(state.source_value(&plan, 0, &clock(true, 0.0)), 0.0);
        // Another track's level is not this follower's.
        state.publish_level(&plan, TRACK + 1, 1.0, block, now);
        assert_eq!(state.sources[0].level, 0.0);

        let read = |state: &ModulationState, now: f64| {
            state.source_value(
                &plan,
                0,
                &ModClock {
                    now,
                    ..clock(true, 0.0)
                },
            )
        };
        // A peak of 0.25 with 6 dB of gain is about 0.5; ten blocks are five attack times.
        for _ in 0..10 {
            now += block;
            state.publish_level(&plan, TRACK, 0.25, block, now);
        }
        let risen = read(&state, now);
        assert!((risen - 0.4988).abs() < 0.01, "{risen}");
        // One release time later the level is down to about 1/e of it.
        for _ in 0..20 {
            now += block;
            state.publish_level(&plan, TRACK, 0.0, block, now);
        }
        let fallen = read(&state, now);
        assert!((fallen / risen - (-1.0f32).exp()).abs() < 0.01, "{fallen}");
        // The level is limited to 1 and a broken peak counts as silence.
        state.publish_level(&plan, TRACK, 50.0, 10.0, now);
        assert!((read(&state, now) - 1.0).abs() < 1e-3);
        state.publish_level(&plan, TRACK, f32::NAN, 10.0, now);
        assert!(read(&state, now) < 1e-3);
        // The track stops rendering: a quarter second later the follower reads 0.
        state.publish_level(&plan, TRACK, 1.0, 10.0, now);
        assert!(read(&state, now + 0.2) > 0.9);
        assert_eq!(read(&state, now + 0.26), 0.0);
    }

    #[test]
    fn note_gated_adsr_follows_held_notes() {
        let kind = SourceKind::Adsr {
            trigger: AdsrTrigger::Notes { track: TRACK },
            attack_ms: 20.0,
            decay_ms: 25.0,
            sustain: 0.5,
            release_ms: 50.0,
        };
        let plan = plan_of(&[(1, kind)], &[]);
        let mut state = started(&plan);
        // 12.5 ms blocks: the attack takes two of them (0.625, then limited to 1).
        let block = 0.0125;
        let at = clock(true, 0.0);
        let run = |state: &mut ModulationState, events: &[&[u8]]| {
            state.publish_notes(&plan, TRACK, events.iter().copied(), block, 0.0);
            state.source_value(&plan, 0, &at)
        };
        assert_eq!(run(&mut state, &[]), 0.0);
        let on: &[u8] = &[0x90, 60, 100];
        // The same note-on seen twice in a block is one held note.
        assert!((run(&mut state, &[on, on]) - 0.625).abs() < 1e-6);
        assert!((run(&mut state, &[]) - 1.0).abs() < 1e-6);
        assert!((run(&mut state, &[]) - 0.75).abs() < 1e-6);
        assert!((run(&mut state, &[]) - 0.5).abs() < 1e-6);
        assert!((run(&mut state, &[]) - 0.5).abs() < 1e-6);
        // A second note while held does not retrigger; releasing one of two keeps the gate.
        assert!((run(&mut state, &[&[0x91, 64, 90]]) - 0.5).abs() < 1e-6);
        assert!((run(&mut state, &[&[0x80, 60, 0]]) - 0.5).abs() < 1e-6);
        // Note-on with velocity 0 releases the last one: 50 ms from 0.5.
        assert!((run(&mut state, &[&[0x90, 64, 0]]) - 0.375).abs() < 1e-6);
        assert!((run(&mut state, &[]) - 0.25).abs() < 1e-6);
        // A new note during the release attacks from where the level is.
        assert!((run(&mut state, &[on]) - 0.875).abs() < 1e-6);
        // All notes off releases; another track's notes do nothing.
        assert!(run(&mut state, &[&[0xb0, 123, 0]]) < 0.875);
        state.publish_notes(&plan, TRACK + 1, [on].into_iter(), block, 0.0);
        assert_eq!(state.sources[0].held, 0);
        for _ in 0..10 {
            run(&mut state, &[]);
        }
        assert_eq!(run(&mut state, &[]), 0.0);
        // Zero times jump: attack and decay pass in a block each.
        let instant = SourceKind::Adsr {
            trigger: AdsrTrigger::Notes { track: TRACK },
            attack_ms: 0.0,
            decay_ms: 0.0,
            sustain: 0.3,
            release_ms: 0.0,
        };
        let plan = plan_of(&[(1, instant)], &[]);
        let mut state = started(&plan);
        state.publish_notes(&plan, TRACK, [on].into_iter(), block, 0.0);
        assert_eq!(state.source_value(&plan, 0, &at), 1.0);
        state.publish_notes(&plan, TRACK, core::iter::empty(), block, 0.0);
        assert!((state.source_value(&plan, 0, &at) - 0.3).abs() < 1e-6);
    }

    #[test]
    fn compile_groups_sorts_and_drops_what_cannot_run() {
        let nan_lfo = SourceKind::Lfo {
            shape: LfoShape::Sine,
            sync: false,
            rate_hz: f64::NAN,
            cycle_beats: 1000.0,
            phase: -2.0,
            unipolar: false,
        };
        let mut assignments = vec![
            assign(1, 9, TargetKind::Pan, 0.5),
            assign(2, TRACK, P0, 5.0),
            assign(1, TRACK, P0, -0.25),
            assign(1, TRACK, TargetKind::Volume, 0.5),
            // Dropped: unknown source, track 0, disabled.
            assign(77, TRACK, TargetKind::Pan, 0.5),
            assign(1, 0, TargetKind::Pan, 0.5),
        ];
        assignments.push(AssignmentDesc {
            enabled: false,
            ..assign(1, 3, TargetKind::Pan, 0.5)
        });
        let plan = plan_of(
            &[
                (1, SourceKind::Macro { value: 7.0 }),
                (0, lfo(LfoShape::Sine)),
                (2, nan_lfo),
                (1, lfo(LfoShape::Square)),
            ],
            &assignments,
        );
        assert_eq!(
            plan.source_count(),
            2,
            "id 0 and the repeated id are dropped"
        );
        assert_eq!(plan.sources[0].kind, SourceKind::Macro { value: 1.0 });
        assert_eq!(
            plan.sources[1].kind,
            SourceKind::Lfo {
                shape: LfoShape::Sine,
                sync: false,
                rate_hz: 1.0,
                cycle_beats: 64.0,
                phase: 0.0,
                unipolar: false,
            }
        );
        let targets: Vec<TargetDesc> = plan.targets().collect();
        assert_eq!(targets.len(), 3);
        assert!(targets.windows(2).all(|w| w[0].track <= w[1].track));
        assert_eq!(plan.range_for(TRACK), 0..2);
        assert_eq!(plan.range_for(9), 2..3);
        assert_eq!(plan.range_for(6), 2..2);
        assert_eq!(plan.range_for(100), 3..3);
        // Both sources of the parameter are grouped; the depth is limited to 1.
        let p0 = plan
            .target_index(TargetDesc {
                track: TRACK,
                kind: P0,
            })
            .and_then(|i| plan.targets.get(i))
            .copied();
        assert_eq!(p0.map(|t| t.count), Some(2));
        let depths: Vec<f32> = plan.contributions.iter().map(|c| c.depth).collect();
        assert!(depths.contains(&1.0) && depths.contains(&-0.25));
        assert!(!plan.is_empty());
        assert!(ModulationPlan::default().is_empty());

        // Limits: sources, targets and contributions beyond the tables are dropped.
        let many = ModulationDesc {
            sources: (1..=100)
                .map(|id| SourceDesc {
                    id,
                    kind: SourceKind::Macro { value: 0.5 },
                })
                .collect(),
            assignments: (0..600)
                .map(|i| assign(1, 1 + i64::from(i % 300), TargetKind::Volume, 0.1))
                .collect(),
            bases: Vec::new(),
            external: Default::default(),
        };
        let plan = ModulationPlan::compile(&many, None);
        assert_eq!(plan.source_count(), MAX_SOURCES);
        assert_eq!(plan.targets.len(), MAX_TARGETS);
        assert!(plan.contributions.len() <= MAX_CONTRIBUTIONS);
        let listed: usize = plan.targets.iter().map(|t| usize::from(t.count)).sum();
        assert!(listed <= plan.contributions.len());
    }

    #[test]
    fn faders_are_modulated_without_being_written_back() {
        let plan = plan_of(
            &[
                (1, SourceKind::Macro { value: 0.5 }),
                (2, SourceKind::Macro { value: 1.0 }),
            ],
            &[
                assign(1, TRACK, TargetKind::Volume, 0.5),
                assign(2, TRACK, TargetKind::Pan, -0.75),
                assign(1, TRACK, TargetKind::Pan, 0.5),
            ],
        );
        let mut state = started(&plan);
        let at = clock(true, 0.0);
        // Volume: 0.5 * 0.5 * 24 dB = +6 dB. Pan: 0.1 - 0.75 + 0.25.
        let (volume, pan) = state.effective_fader(&plan, TRACK, &at, 0.5, 0.1);
        assert!((volume - 0.5 * 10.0f32.powf(0.3)).abs() < 1e-6, "{volume}");
        assert!((pan + 0.4).abs() < 1e-6, "{pan}");
        // Another track is untouched.
        assert_eq!(state.effective_fader(&plan, 6, &at, 0.5, 0.1), (0.5, 0.1));
        // The UI sees both the base and the modulated value.
        let index = plan.target_index(TargetDesc {
            track: TRACK,
            kind: TargetKind::Volume,
        });
        let shown = index.and_then(|i| state.display(i));
        assert_eq!(shown.map(|d| d.base), Some(0.5));
        assert_eq!(shown.map(|d| d.value), Some(volume));
        // Limits: volume 0..=4, pan -1..=1. A macro moves without a new plan.
        state.set_macro(&plan, 1, 9.0);
        let (volume, pan) = state.effective_fader(&plan, TRACK, &at, 3.9, 0.9);
        assert_eq!((volume, pan), (4.0, 0.65));
        state.set_macro(&plan, 2, 0.0);
        assert_eq!(state.effective_fader(&plan, TRACK, &at, 1.0, 0.9).1, 1.0);
    }

    #[test]
    fn parameters_are_an_overlay_over_the_base() {
        let plan = plan_of(
            &[(1, SourceKind::Macro { value: 0.5 })],
            &[
                assign(1, TRACK, P0, 0.5),
                assign(
                    1,
                    TRACK,
                    TargetKind::Parameter {
                        slot: 0,
                        parameter: 3,
                    },
                    0.2,
                ),
                assign(
                    1,
                    TRACK,
                    TargetKind::Parameter {
                        slot: 4,
                        parameter: 0,
                    },
                    0.2,
                ),
            ],
        );
        let mut state = started(&plan);
        let at = clock(true, 0.0);
        let mut params = Params {
            values: [0.4, 0.0, 0.0, 0.5],
            writes: 0,
        };
        let p0 = plan
            .target_index(TargetDesc {
                track: TRACK,
                kind: P0,
            })
            .unwrap_or(usize::MAX);
        assert_eq!(state.base_of(p0), None);

        let block = |state: &mut ModulationState, params: &mut Params| {
            state.begin_block(&plan, TRACK, params);
            let base_seen = params.values[0];
            state.apply_parameters(&plan, TRACK, &at, params);
            base_seen
        };
        // First block: the live value is the base; base + 0.5 * 0.5 is applied.
        block(&mut state, &mut params);
        assert!((params.values[0] - 0.65).abs() < 1e-6);
        assert_eq!(state.base_of(p0), Some(0.4));
        // Later blocks: automation and touch detection see the base, not base + modulation,
        // and the modulation does not accumulate.
        for _ in 0..5 {
            let seen = block(&mut state, &mut params);
            assert_eq!(seen, 0.4);
            assert!((params.values[0] - 0.65).abs() < 1e-6);
        }
        // A parameter that quantizes its value still gets its base back (read-back match).
        assert_eq!(params.values[3], 0.5);
        // The user moves the control: that becomes the base.
        params.values[0] = 0.1;
        let seen = block(&mut state, &mut params);
        assert_eq!(seen, 0.1);
        assert!((params.values[0] - 0.35).abs() < 1e-6);
        assert_eq!(state.base_of(p0), Some(0.1));
        // Automation writes between the two calls: the automated value is the new base.
        state.begin_block(&plan, TRACK, &mut params);
        params.values[0] = 0.9;
        state.apply_parameters(&plan, TRACK, &at, &mut params);
        assert_eq!(params.values[0], 1.0, "limited to 0..=1");
        assert_eq!(state.base_of(p0), Some(0.9));
        assert_eq!(
            state.display(p0),
            Some(TargetDisplay {
                value: 1.0,
                base: 0.9
            })
        );
        // A saved base wins over the live value once.
        state.set_pending_base(p0, 0.2);
        state.set_pending_base(p0, f32::NAN);
        block(&mut state, &mut params);
        assert!((params.values[0] - 0.45).abs() < 1e-6);
        block(&mut state, &mut params);
        assert!((params.values[0] - 0.45).abs() < 1e-6);
        // Another track's block touches nothing.
        let writes = params.writes;
        state.begin_block(&plan, 6, &mut params);
        state.apply_parameters(&plan, 6, &at, &mut params);
        assert_eq!(params.writes, writes);
    }

    #[test]
    fn state_survives_a_new_plan_and_removed_targets_are_reported() {
        let follower = SourceKind::EnvelopeFollower {
            track: TRACK,
            attack_ms: 1.0,
            release_ms: 1000.0,
            gain_db: 0.0,
        };
        let first = plan_of(
            &[(1, SourceKind::Macro { value: 0.5 }), (2, follower)],
            &[
                assign(1, TRACK, P0, 0.5),
                assign(2, TRACK, TargetKind::Volume, 1.0),
            ],
        );
        let mut state = started(&first);
        let at = clock(true, 0.0);
        let mut params = Params {
            values: [0.4, 0.0, 0.0, 0.0],
            writes: 0,
        };
        state.apply_parameters(&first, TRACK, &at, &mut params);
        state.publish_level(&first, TRACK, 1.0, 1.0, at.now);
        let followed = state.source_value(&first, 1, &at);
        assert!(followed > 0.9);

        // Edit: a new source in front, the macro at another value, the volume target gone,
        // a pan target added.
        let desc = ModulationDesc {
            sources: vec![
                SourceDesc {
                    id: 3,
                    kind: lfo(LfoShape::Square),
                },
                SourceDesc {
                    id: 2,
                    kind: follower,
                },
                SourceDesc {
                    id: 1,
                    kind: SourceKind::Macro { value: 0.25 },
                },
            ],
            assignments: vec![
                assign(3, 2, TargetKind::Pan, 1.0),
                assign(1, TRACK, P0, 0.5),
            ],
            bases: Vec::new(),
            external: Default::default(),
        };
        let second = ModulationPlan::compile(&desc, Some(&first));
        let volume_index = first.target_index(TargetDesc {
            track: TRACK,
            kind: TargetKind::Volume,
        });
        assert_eq!(second.removed().len(), 1);
        assert_eq!(
            second.removed().first().map(|r| r.previous_index),
            volume_index
        );
        let mut next = ModulationState::new();
        next.adopt(&second, &state);
        // The follower kept its level at its new index, the macro took the plan's value.
        assert_eq!(second.source_index(2), Some(1));
        assert_eq!(next.source_value(&second, 1, &at), followed);
        assert_eq!(next.source_value(&second, 2, &at), 0.25);
        // The parameter kept its base at its new index: no jump, the base is put back.
        let p0 = second
            .target_index(TargetDesc {
                track: TRACK,
                kind: P0,
            })
            .unwrap_or(usize::MAX);
        assert_eq!(next.base_of(p0), Some(0.4));
        next.begin_block(&second, TRACK, &mut params);
        assert_eq!(params.values[0], 0.4);
        next.apply_parameters(&second, TRACK, &at, &mut params);
        assert!((params.values[0] - 0.525).abs() < 1e-6);
        // The new pan target starts idle.
        let pan = second
            .target_index(TargetDesc {
                track: 2,
                kind: TargetKind::Pan,
            })
            .unwrap_or(usize::MAX);
        assert_eq!(next.display(pan), None);
    }
}
