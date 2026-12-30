//! Engine-side session description: pure, project-independent data the control side builds and
//! compiles into a [`SessionPlan`](crate::plan::SessionPlan) with a
//! [`SessionCompiler`](crate::plan::SessionCompiler).
//!
//! Nothing here knows about `.hyperion` files; the application translates the
//! project model into a [`SessionDesc`]. Positions and lengths are quarter-note beats, gains are
//! linear, pan is `-1..=1` (legacy units).

use core::fmt;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use hyperion_core::{AudioBuffer, BusLayout, ParamId, Processor, Tail};

use crate::automation::AutomationLane;
use crate::automation_modes::AutomationMode;
use crate::automation_write::AutomationWrite;
use crate::clip::{AudioClipParams, ClipEnvelopeDesc, ClipReader, MemoryClipReader, SourceInfo};
pub use crate::master_stage::MasterStageDesc;
use crate::midi_clip::MidiClipDesc;
use crate::modulation::ModulationDesc;
use crate::pattern::{PatternClipRef, PatternSetSnapshot};
use crate::plan::{HostLevels, InstrumentHost};
use crate::tempo::TempoMap;
use hyperion_midi::midifx::MidiFxProcessor;

/// Audio media a clip plays: describes itself and opens readers. Opening happens off the audio
/// thread when a session is compiled; the reader then moves to the audio thread.
pub trait ClipSource: Send + Sync + fmt::Debug {
    /// Format of the media.
    fn info(&self) -> SourceInfo;
    /// Opens a new reader positioned at the start. May allocate and do I/O.
    fn open(&self) -> Box<dyn ClipReader>;
    /// The plan a stretched source plays under
    /// ([`StretchedClipSource`](crate::clip_stretch::StretchedClipSource)), for inspection;
    /// `None` for any other source.
    fn stretch_plan(&self) -> Option<&crate::clip_stretch::StretchPlan> {
        None
    }
    /// The whole media is held in memory: a reader still plays it, and it can be read as a
    /// whole, after its file is gone from disk (a save writes it back).
    /// `false` for streamed media.
    fn is_resident(&self) -> bool {
        false
    }
}

/// In-memory clip media (decoded audio), shared by every clip that plays it.
#[derive(Debug, Clone)]
pub struct MemoryClipSource {
    buffer: Arc<AudioBuffer>,
    sample_rate: f64,
}

impl MemoryClipSource {
    /// Media held in `buffer` at `sample_rate`.
    pub fn new(buffer: Arc<AudioBuffer>, sample_rate: f64) -> Self {
        Self {
            buffer,
            sample_rate,
        }
    }

    /// The audio data.
    pub fn buffer(&self) -> &Arc<AudioBuffer> {
        &self.buffer
    }
}

impl ClipSource for MemoryClipSource {
    fn is_resident(&self) -> bool {
        true
    }

    fn info(&self) -> SourceInfo {
        MemoryClipReader::new(Arc::clone(&self.buffer), self.sample_rate).info()
    }

    fn open(&self) -> Box<dyn ClipReader> {
        Box::new(MemoryClipReader::new(
            Arc::clone(&self.buffer),
            self.sample_rate,
        ))
    }
}

/// An audio clip on a track.
#[derive(Debug, Clone)]
pub struct AudioClipDesc {
    /// Placement, gain, fades, pitch (project units).
    pub params: AudioClipParams,
    /// The media.
    pub source: Arc<dyn ClipSource>,
}

/// Stable track identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TrackId(pub u64);

/// Stable insert (plug-in slot instance) identity. An insert keeps its processor instance and
/// state across session updates as long as its id stays the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InsertId(pub u64);

/// Kind of mixer node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TrackKind {
    /// Audio track (clips, input).
    Audio,
    /// Instrument track (MIDI clips into the first insert).
    Instrument,
    /// Group bus.
    Bus,
    /// Aux bus.
    Aux,
    /// Return bus.
    Return,
    /// The master bus (exactly one per session).
    Master,
}

impl TrackKind {
    /// Audio and instrument tracks are sources: they take part in solo and play clips.
    pub fn is_source(self) -> bool {
        matches!(self, Self::Audio | Self::Instrument)
    }

    /// From the 1.x number (0 audio, 1 instrument, 2 bus, 3 aux, 4 return, 6 master).
    /// VCA (5) and control room (7) are not audio nodes in the engine.
    pub fn from_legacy(value: i64) -> Option<Self> {
        match value {
            0 => Some(Self::Audio),
            1 => Some(Self::Instrument),
            2 => Some(Self::Bus),
            3 => Some(Self::Aux),
            4 => Some(Self::Return),
            6 => Some(Self::Master),
            _ => None,
        }
    }
}

/// Where a route taps its source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SendPoint {
    /// After the insert chain, before mono switch and fader (legacy pre-fader tap).
    Pre,
    /// After the fader and pan.
    #[default]
    Post,
    /// A compressor key: after the insert chain and the console, before mute, solo, mono,
    /// fader and pan. The source track keeps playing while it is muted or soloed out, so a
    /// key keeps working whatever the listener hears of it. The route's pan is not applied.
    /// A 2.0 addition for the console compressor's key track; legacy keys are `Post`.
    Key,
}

/// What a route feeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RouteKind {
    /// Into the destination's main input (summed).
    #[default]
    Audio,
    /// Into the destination's sidechain input (averaged over sources, legacy).
    Sidechain,
}

/// A connection between two tracks (an entry of `mixerRoutes` in the project).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RouteDesc {
    /// Source track.
    pub source: TrackId,
    /// Destination track (bus/aux/return/master, or any track for sidechains).
    pub destination: TrackId,
    /// Audio or sidechain.
    pub kind: RouteKind,
    /// Tap point.
    pub point: SendPoint,
    /// Linear gain (legacy clamps generic routes to ±16).
    pub gain: f32,
    /// Balance pan of the route (-1..=1).
    pub pan: f32,
    /// Disabled routes are ignored.
    pub enabled: bool,
}

impl RouteDesc {
    /// Enabled post-fader audio route with unity gain and centre pan.
    pub fn audio(source: TrackId, destination: TrackId) -> Self {
        Self {
            source,
            destination,
            kind: RouteKind::Audio,
            point: SendPoint::Post,
            gain: 1.0,
            pan: 0.0,
            enabled: true,
        }
    }
}

/// One channel of a pattern's mixer, seen from outside the pattern ([`CrossKeyDesc`],
/// [`CrossSendDesc`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PatternChannelRef {
    /// Pattern number, `0..PATTERN_COUNT`.
    pub pattern: u16,
    /// Mixer channel, `1..MIXER_CHANNELS` (0, the pattern's master, takes and gives nothing
    /// here: its signal is the track's).
    pub channel: u8,
}

/// Where a signal that crosses the pattern mixers and the track mixer comes from or goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MixPoint {
    /// A track of the session.
    Track(TrackId),
    /// A channel of a pattern's mixer: behind the channel's fader and pan as a source, in front
    /// of its inserts as a destination. A pattern that plays on several tracks is one source,
    /// the sum of what plays; a pattern that does not play is silent.
    PatternChannel(PatternChannelRef),
}

/// What a [`CrossKeyDesc`] keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyTarget {
    /// The key input a track's inserts and its console compressor share (what a
    /// [`RouteKind::Sidechain`] route feeds). The master is a track here.
    Track(TrackId),
    /// One insert of a track that has a key of its own: it hears its
    /// [`TrackDesc::insert_keys`] and the cross keys with this target together, and nothing of
    /// the shared key.
    Insert(InsertId),
    /// One slot of a [`PatternChainDesc`], next to that slot's own
    /// [`keys`](PatternChainDesc::keys).
    PatternInsert(InsertId),
    /// The console compressor of a pattern channel ([`PatternConsoleDesc`]). Its desc must ask
    /// for the external key; the sources may be channels of the same pattern.
    PatternConsole(PatternChannelRef),
}

/// A sidechain key with a pattern channel on one side at least: pattern to pattern, pattern to
/// track or track to pattern. (Track to track stays a [`RouteDesc`] or an [`InsertKeyDesc`], a
/// slot keyed from its own pattern stays in [`PatternChainDesc::keys`].)
///
/// All sources of one target are averaged, whichever way they are described; a silent source
/// counts. Source and target meet at the same sample: plug-in delay on the way is compensated.
///
/// A pattern channel keys with its output, behind its fader, pan and mute, as inside its own
/// pattern; mute and solo of the track that plays the pattern do not stop a key. A track keys a
/// slot behind its fader and a channel's console compressor at [`SendPoint::Key`], as it does
/// on a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CrossKeyDesc {
    /// The signal that keys.
    pub source: MixPoint,
    /// What it keys.
    pub target: KeyTarget,
}

/// A send with a pattern channel on one side at least. (Track to track stays a [`RouteDesc`], a
/// send inside one pattern stays in its [`MixerChannelDesc`](crate::pattern::MixerChannelDesc).)
///
/// A send into a pattern channel is heard once however many tracks play the pattern, and only
/// while the pattern plays.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CrossSendDesc {
    /// The signal that is sent.
    pub source: MixPoint,
    /// A bus, aux, return or master track, or a pattern channel.
    pub destination: MixPoint,
    /// Linear gain, clamped as [`RouteDesc::gain`].
    pub gain: f32,
    /// Balance pan of the send (-1..=1).
    pub pan: f32,
    /// Where a track is tapped ([`SendPoint::Pre`] or [`SendPoint::Post`]). A pattern channel
    /// is always tapped behind its fader, as the sends of its own mixer are.
    pub point: SendPoint,
    /// A send that is off is ignored.
    pub enabled: bool,
}

/// Creates a fresh processor instance for an insert (called off the audio thread).
pub type ProcessorFactory = Arc<dyn Fn() -> Box<dyn Processor> + Send + Sync>;

/// Finds a lane instrument's editor wake flag ([`LaneInstrumentDesc::wake`]). Called on the
/// control thread when a plan is compiled, after the instrument was created.
pub type WakeSource = Arc<dyn Fn() -> Option<Arc<AtomicBool>> + Send + Sync>;

/// One instrument editor's wake flag on a track ([`TrackDesc::editor_wakes`]).
#[derive(Clone)]
pub struct EditorWake(pub WakeSource);

impl fmt::Debug for EditorWake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EditorWake")
    }
}

/// Automation of one processor parameter. Values are the parameter's normalized `0..=1` range;
/// the engine sends them as parameter events on a 32-sample grid of absolute timeline positions.
#[derive(Debug, Clone)]
pub struct ParamLaneDesc {
    /// The parameter.
    pub param: ParamId,
    /// Breakpoints (beats, normalized value).
    pub lane: AutomationLane,
}

/// A processor instance owned by the application and lent to the engine (hosted plug-ins: one
/// instance, paired with its controller, prepared and released on the plug-in main thread).
///
/// The handle is the way in and the way back: the compiler takes the processor out when the
/// insert first enters a plan (and prepares it), and when the insert leaves the session the
/// engine puts the processor back here instead of releasing and dropping it. That happens where
/// the retired plan is dropped:
/// [`EngineHandle::collect_garbage`](crate::EngineHandle::collect_garbage), the end of an
/// offline render, or the drop of a plan that was never sent. The application then
/// [`take`](Self::take)s it, releases it and drops it with its controller, or prepares it again
/// and lends it to the next plan.
#[derive(Clone)]
pub struct InsertInstance(Arc<Mutex<Option<Box<dyn Processor>>>>);

impl InsertInstance {
    /// Lends `processor` (not prepared yet, or released).
    pub fn new(processor: Box<dyn Processor>) -> Self {
        Self(Arc::new(Mutex::new(Some(processor))))
    }

    /// Takes the processor out: `None` while the engine holds it. Not real-time safe.
    pub fn take(&self) -> Option<Box<dyn Processor>> {
        hyperion_rt::no_alloc::note_blocking_call();
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    /// `true` while the processor is here (not in a plan).
    pub fn is_home(&self) -> bool {
        hyperion_rt::no_alloc::note_blocking_call();
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Puts a processor back (the engine, when the insert retires).
    pub(crate) fn give_back(&self, processor: Box<dyn Processor>) {
        hyperion_rt::no_alloc::note_blocking_call();
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(processor);
    }
}

impl fmt::Debug for InsertInstance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InsertInstance")
            .field("home", &self.is_home())
            .finish()
    }
}

/// How the instrument of a track (its first insert) takes MPE. The clip player sends per-note
/// expression on member
/// channels with a pitch bend range of 48 semitones, announced by RPN.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MpeSlotDesc {
    /// The instrument follows the bend range and zone messages itself: its MIDI is passed on
    /// unchanged.
    pub hears_rpn: bool,
    /// The instrument bends per channel (without hearing RPN): pitch bend is rescaled to the
    /// 48 semitones a member channel means. Otherwise it is a single-channel instrument: the
    /// expression of the latest note moves to channel 1 and bends are rescaled to
    /// [`bend_range_semitones`](Self::bend_range_semitones).
    pub per_note: bool,
    /// Bend range of a single-channel instrument, in semitones (legacy default 2).
    pub bend_range_semitones: f64,
    /// The instrument's "MPE" on/off parameter: switched on when the first note arrives on a
    /// member channel; the instrument then counts as bending per channel.
    pub mpe_switch: Option<ParamId>,
    /// The instrument takes per-note tuning natively (VST3 / CLAP tuning note expression): the
    /// member channels' bends go to it as tuning expressions on their notes, whatever
    /// [`hears_rpn`](Self::hears_rpn) and [`per_note`](Self::per_note) say.
    pub native_tuning: bool,
}

/// Shape between a controller and the parameter it moves (saved as
/// `0..=6` in this order). The controller position is `0..=1`; the result is clamped to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RemoteCurve {
    /// The position as it is.
    #[default]
    Linear,
    /// `1 - x`.
    Invert,
    /// `x / 2`.
    Half,
    /// `2 x`.
    Double,
    /// `x²`.
    Square,
    /// `√x`.
    SquareRoot,
    /// Legacy "bipolar": `0.5 + (2 x - 1) / 2`, which is the position itself.
    Bipolar,
}

/// Where a learning remote mapping reports the controller it adopted. Clones share the cell;
/// the control thread polls [`learned`](Self::learned) and stores the controller in the
/// project (the engine keeps it across session updates on its own).
#[derive(Debug, Clone)]
pub struct RemoteLearn(Arc<AtomicU8>);

impl RemoteLearn {
    const NONE: u8 = u8::MAX;

    /// The controller the mapping adopted, once it heard one.
    #[must_use]
    pub fn learned(&self) -> Option<u8> {
        let controller = self.0.load(Ordering::Relaxed);
        (controller != Self::NONE).then_some(controller)
    }

    /// Real-time safe.
    pub(crate) fn set(&self, controller: u8) {
        self.0.store(controller & 0x7f, Ordering::Relaxed);
    }
}

impl Default for RemoteLearn {
    fn default() -> Self {
        Self(Arc::new(AtomicU8::new(Self::NONE)))
    }
}

/// A MIDI controller that moves a parameter of one insert (see [`TrackDesc::remote_mappings`]).
#[derive(Debug, Clone)]
pub struct RemoteMappingDesc {
    /// The insert on this track.
    pub insert: InsertId,
    /// Its parameter; it receives normalized values `0..=1`.
    pub param: ParamId,
    /// MIDI channel `1..=16`, or `0` for every channel.
    pub channel: u8,
    /// Controller number `0..=127`; `None` adopts the first controller that arrives on the
    /// channel and reports it through [`learn`](Self::learn).
    pub controller: Option<u8>,
    /// Shape between controller and parameter.
    pub curve: RemoteCurve,
    /// Time the parameter takes to follow the controller, in milliseconds (`0`: at once).
    pub smoothing_ms: f32,
    /// Reports the adopted controller of a learning mapping.
    pub learn: RemoteLearn,
}

/// The host levels of one insert (see [`TrackDesc::insert_levels`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InsertLevelsDesc {
    /// The insert.
    pub insert: InsertId,
    /// Its trims and matching.
    pub levels: HostLevels,
}

/// The sidechain key of one insert (see [`TrackDesc::insert_keys`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InsertKeyDesc {
    /// The insert.
    pub insert: InsertId,
    /// The tracks that key it, each once; none: it hears silence.
    pub sources: Vec<TrackId>,
}

/// Inserts of one track that can have a key of their own ([`TrackDesc::insert_keys`]).
pub const MAX_INSERT_KEYS: usize = 63;

/// An instrument further down a track's insert chain (see [`TrackDesc::insert_instruments`]).
#[derive(Debug, Clone, PartialEq)]
pub struct InsertInstrumentDesc {
    /// The insert.
    pub insert: InsertId,
    /// How it takes MPE; `None` passes the MIDI it hears on unchanged.
    pub mpe: Option<MpeSlotDesc>,
    /// Its host volume and pitch; `None` leaves both neutral.
    pub host: Option<InstrumentHost>,
    /// Automation of its host volume, encoded as [`TrackDesc::instrument_volume_lane`]. While
    /// the transport rolls, its value at the start of each segment replaces the volume. A
    /// track whose mode writes records it (with or without points), keyed
    /// `parameter_key(position of the insert, -102)`; its live control is
    /// [`TrackChange::InsertInstrumentHost`](crate::plan::TrackChange::InsertInstrumentHost).
    pub volume_lane: Option<AutomationLane>,
    /// Automation of its host pitch, encoded as [`TrackDesc::instrument_pitch_lane`]; read and
    /// written as [`volume_lane`](Self::volume_lane) is (key `-103`).
    pub pitch_lane: Option<AutomationLane>,
}

/// The scale one instrument plays in ([`TrackDesc::tunings`]). The table is made off the audio
/// thread; a 12-tone equal one is left out, so such an instrument's events are not touched.
#[derive(Debug, Clone)]
pub struct InstrumentTuning {
    /// The instrument: an insert or a pattern lane's instrument.
    pub insert: InsertId,
    /// What each key plays.
    pub table: Arc<hyperion_midi::scale::TuningTable>,
    /// How the instrument is told.
    pub delivery: hyperion_midi::retune::Delivery,
}

/// Automation of the slot mix and the slot switch of one insert (see
/// [`TrackDesc::insert_slot_lanes`]; legacy lane parameters -100 and -101).
#[derive(Debug, Clone)]
pub struct InsertSlotLanesDesc {
    /// The insert.
    pub insert: InsertId,
    /// Automation of the slot's wet/dry mix (`0..=1`, see [`InsertDesc::mix`]). Ignored for
    /// the instrument of an instrument track.
    pub mix: Option<AutomationLane>,
    /// Automation of the slot switch: a value of 0.5 or more switches the insert on, a lower
    /// one off. The lane decides while the transport rolls, whatever [`InsertDesc::bypass`]
    /// says.
    pub enabled: Option<AutomationLane>,
}

/// One cue mix (see [`SessionDesc::cue_mixes`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CueMixDesc {
    /// The mix is written to its outputs.
    pub enabled: bool,
    /// Mute.
    pub muted: bool,
    /// Linear gain `0..=2`.
    pub gain: f32,
    /// Device output channel of the left side (`None`: not connected).
    pub out_left: Option<u16>,
    /// Device output channel of the right side.
    pub out_right: Option<u16>,
}

impl Default for CueMixDesc {
    /// The legacy defaults: off, unity gain, no outputs.
    fn default() -> Self {
        Self {
            enabled: false,
            muted: false,
            gain: 1.0,
            out_left: None,
            out_right: None,
        }
    }
}

/// A track's send into a cue mix.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CueSendDesc {
    /// The cue mix, `0..4`; other values are ignored.
    pub mix: u8,
    /// Linear level `0..=2`.
    pub level: f32,
    /// Pan `-1..=1` (constant power, +3 dB in the centre).
    pub pan: f32,
    /// Tapped before the fader (after the inserts) instead of behind fader and pan.
    pub pre_fader: bool,
}

/// The device input a track monitors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InputMonitor {
    /// Device input channel (the left one of a stereo input).
    pub left: u16,
    /// Right device input channel; `None` for a mono input (heard on both sides).
    pub right: Option<u16>,
}

/// Feeds a track from an auxiliary output bus of the instrument on another track
/// (multi-output instruments; 1.x).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AuxOutputTap {
    /// The track whose first insert is the instrument.
    pub source: TrackId,
    /// The auxiliary output bus, counted from 1 (the instrument's main output is bus 0 and
    /// stays on its own track). A bus the instrument does not have is silent.
    pub bus: u16,
}

/// The MIDI target of a track ([`TrackDesc::midi_target`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MidiTargetDesc {
    /// The track whose inserts hear the MIDI.
    pub track: TrackId,
    /// The MIDI channel every channel message is sent on, `1..=16` (other values count as 1).
    /// Events without a channel (parameters, SysEx) are not sent.
    pub channel: u8,
}

/// The MIDI output port of one insert of a track ([`TrackDesc::midi_port`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MidiPortDesc {
    /// The insert of the track whose processor sends the MIDI.
    pub insert: InsertId,
    /// The instrument track that hears it.
    pub track: TrackId,
}

impl MidiTargetDesc {
    /// The channel as the 0-based nibble of a status byte.
    #[must_use]
    pub fn nibble(self) -> u8 {
        if (1..=16).contains(&self.channel) {
            self.channel - 1
        } else {
            0
        }
    }
}

/// The audio half of a track's MIDI FX chain (`hyperion_midi::midifx`), lent to the engine.
///
/// The application keeps the control half (`MidiFxChain`: unit types, parameters) and this
/// handle. The compiler takes the processor out when it is here and prepares it; a later plan
/// naming the same handle gets the running processor at the plan swap, so held keys and
/// arpeggiator phase carry over. When no plan names the handle any more the engine puts the
/// processor back (where the retired plan is dropped), and it can be lent again.
#[derive(Clone)]
pub struct MidiFxInstance(Arc<Mutex<Option<Box<MidiFxProcessor>>>>);

impl MidiFxInstance {
    /// Lends `processor`.
    #[must_use]
    pub fn new(processor: MidiFxProcessor) -> Self {
        Self(Arc::new(Mutex::new(Some(Box::new(processor)))))
    }

    /// Takes the processor out: `None` while the engine holds it. Not real-time safe.
    #[must_use]
    pub fn take(&self) -> Option<Box<MidiFxProcessor>> {
        hyperion_rt::no_alloc::note_blocking_call();
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    /// `true` while the processor is here (not in a plan).
    #[must_use]
    pub fn is_home(&self) -> bool {
        hyperion_rt::no_alloc::note_blocking_call();
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Puts the processor back (the engine, when the chain leaves the session).
    pub(crate) fn give_back(&self, processor: Box<MidiFxProcessor>) {
        hyperion_rt::no_alloc::note_blocking_call();
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(processor);
    }

    /// Both handles name the same chain.
    pub(crate) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl fmt::Debug for MidiFxInstance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MidiFxInstance")
            .field("home", &self.is_home())
            .finish()
    }
}

/// Where an insert gets its processor.
#[derive(Clone)]
pub enum InsertSource {
    /// The engine creates the processor with this factory when the id is new to it, and
    /// releases and drops it when the insert leaves the session (built-in processors).
    Factory(ProcessorFactory),
    /// The application lends one instance and gets it back (see [`InsertInstance`]).
    Instance(InsertInstance),
}

impl fmt::Debug for InsertSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Factory(_) => f.write_str("Factory"),
            Self::Instance(instance) => f.debug_tuple("Instance").field(instance).finish(),
        }
    }
}

/// An insert slot.
#[derive(Clone)]
pub struct InsertDesc {
    /// Instance identity.
    pub id: InsertId,
    /// Where the processor comes from when the id is new to the engine.
    pub source: InsertSource,
    /// Bus layout negotiated with the processor (main stereo, optional sidechain).
    pub layout: BusLayout,
    /// Bypassed inserts are skipped (state kept).
    pub bypass: bool,
    /// Parameter automation.
    pub param_lanes: Vec<ParamLaneDesc>,
    /// Wet/dry mix of the slot: 1 is the insert's output alone (the default), 0 the signal
    /// that entered the slot, in between a linear blend. Limited to `0..=1`; a value that is
    /// not finite counts as 1. The dry signal is delayed by the insert's latency, so both
    /// meet at the same sample. Ignored for the instrument of an instrument track.
    pub mix: f32,
    /// MIDI input channel of the slot: 0 (the default) hears every channel, 1..=16 only
    /// that channel of the track's MIDI (clips, pattern lanes and live input); other values
    /// count as 0. Releases (note-offs, the channel mode controllers 120 and up) and events
    /// without a channel always pass; a slot on channel 1 also hears the member channels of
    /// an announced MPE lower zone. Every track insert hears the track's MIDI through its
    /// own channel (the first insert's MPE adaptation and host pitch apply to it, a later
    /// instrument's to that one, see [`TrackDesc::insert_instruments`]); clip chain inserts
    /// hear none.
    pub midi_channel: u8,
    /// The processor sends MIDI out (an arpeggiator, a chord or a MIDI effect plug-in that
    /// declares a MIDI output). When the slot hears every channel and is neither the first
    /// insert of an instrument track with an MPE adaptation or an instrument host nor a later
    /// instrument that adapts or transposes ([`TrackDesc::insert_instruments`]), what it sends
    /// replaces the track's MIDI for the inserts behind it (legacy: such a slot processes the
    /// chain's MIDI buffer in place). A slot without a MIDI output
    /// (`false`, the default) leaves the track's MIDI to them as it was.
    pub midi_out: bool,
    /// When the engine leaves the slot out while its input is quiet ([`IdleSkip`]); the
    /// default never does.
    pub idle: IdleSkip,
}

/// When an effect slot is left out of the signal path while its input is quiet (legacy
/// "Smart Idle" and "Process Inactive Inputs").
///
/// A block is quiet for the slot when it hears no event, the peak of its main and sidechain
/// input stays at or below 1e-7, and the slot is not the instrument of an instrument track.
/// The engine counts quiet blocks in a row (the count survives plan swaps); a slot that is
/// left out is not called and the signal passes it unchanged, until a block that is not
/// quiet (a shorter block, whose tail limit is more blocks, does not wake it). The
/// instrument of an instrument track is never left out.
///
/// Parameters while a slot is left out:
/// - Automation, controller (remote) and modulation values reach the slot as parameter
///   events, so a lane or controller that moves is not quiet and wakes the slot in that block;
///   a lane that holds its value sends nothing and lets it sleep.
/// - A plug-in's own edits (its editor, a host knob) are not engine events and do not wake
///   it. They are not lost: a hosted plug-in's controller keeps the value at once (the editor
///   shows it) and queues the change for the processor, coalesced per parameter when the queue
///   is full (`hyperion-plugin-host` `ParamSender`); the first block processed after the slot
///   wakes delivers it at frame 0. A stock plug-in's parameters are atomic values its next
///   processed block reads.
///
/// The slot's own output (live only; offline nothing sleeps): many plug-ins ring on after
/// their input stops and still declare no tail ([`Tail::None`]; measured on hosted delays and
/// reverbs), so with smart idle quiet input alone does not put a slot to sleep once it rang.
/// While the input is quiet the engine also scans the slot's output ([`IdleRing`]): a slot
/// whose output rose above [`IdleSkip::QUIET_OUTPUT_PEAK`] behind quiet input sleeps only
/// after its output then stayed at or below it for [`IdleSkip::RING_HOLD_SECONDS`] (longer
/// than the gap between two echoes of a long delay), or after
/// [`IdleSkip::RING_CAP_SECONDS`] of quiet input for one that never settles (a self-noise
/// floor, a drone); going to sleep after it rang fades its last output out. A slot whose
/// output stayed quiet keeps the legacy limit. [`Tail::None`] therefore means "trust the
/// output", a finite tail is still waited for in full, and [`Tail::Infinite`] never sleeps.
/// "Process inactive inputs" off keeps its plain 2-block rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdleSkip {
    /// Left out after more than `max(64, tail blocks)` quiet blocks, where tail blocks is
    /// `ceil(tail frames / block frames) + 2`; never for an infinite tail.
    pub smart_idle: bool,
    /// Called on quiet input too; `false` leaves the slot out after more than 2 quiet blocks.
    pub process_inactive_inputs: bool,
}

impl IdleSkip {
    /// Never left out (the engine's default).
    pub const NEVER: Self = Self {
        smart_idle: false,
        process_inactive_inputs: true,
    };
    /// The legacy slot defaults: smart idle on, inactive inputs processed.
    pub const LEGACY: Self = Self {
        smart_idle: true,
        process_inactive_inputs: true,
    };

    /// Most quiet blocks counted (legacy: one million).
    pub const MAX_QUIET_BLOCKS: u32 = 1_000_000;

    /// Peak at or below which a block's input counts as quiet (legacy: 1e-7).
    pub const QUIET_PEAK: f32 = 1.0e-7;

    /// Peak at or below which a slot's own output counts as quiet behind quiet input (about
    /// -90 dBFS): far below hearing, and above the self-noise floor some plug-ins keep
    /// (about -98 dBFS measured on a hosted delay).
    pub const QUIET_OUTPUT_PEAK: f32 = 3.2e-5;

    /// How long the output of a slot that rang behind quiet input stays quiet before the slot
    /// may sleep.
    pub const RING_HOLD_SECONDS: f64 = 4.0;

    /// Quiet input after which a slot that keeps sounding sleeps anyway (with a fade).
    pub const RING_CAP_SECONDS: f64 = 30.0;

    /// `true` when this rule may leave a slot out at all.
    #[must_use]
    pub fn skips(self) -> bool {
        self.smart_idle || !self.process_inactive_inputs
    }

    /// `true` when a slot with `tail`, after `quiet_blocks` quiet blocks in a row, is left
    /// out of a block of `block_frames` frames.
    #[must_use]
    pub fn leaves_out(self, quiet_blocks: u32, tail: Tail, block_frames: u32) -> bool {
        if !self.process_inactive_inputs && quiet_blocks > 2 {
            return true;
        }
        if !self.smart_idle {
            return false;
        }
        // In f64, never narrowed: a long tail must not wrap into a short one.
        let tail_blocks = match tail {
            Tail::None => 2.0,
            Tail::Frames(frames) => {
                (f64::from(frames) / f64::from(block_frames.max(1))).ceil() + 2.0
            }
            Tail::Infinite => return false,
        };
        f64::from(quiet_blocks) > tail_blocks.max(64.0)
    }
}

impl IdleSkip {
    /// `true` when the slot's own output, as `ring` counted it, lets a slot that
    /// [`leaves_out`](Self::leaves_out) allows sleep (see the type's notes), at `sample_rate`.
    #[must_use]
    pub fn output_rests(self, ring: IdleRing, sample_rate: f64) -> bool {
        if !self.process_inactive_inputs || !ring.rang {
            return true;
        }
        let seconds = |frames: u32| f64::from(frames) / sample_rate.max(1.0);
        seconds(ring.quiet_out_frames) >= Self::RING_HOLD_SECONDS
            || seconds(ring.quiet_in_frames) >= Self::RING_CAP_SECONDS
    }
}

/// What smart idle knows of a slot's output while its input is quiet ([`IdleSkip`]); carried
/// across plan swaps with the quiet count. Real-time safe (plain counters).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IdleRing {
    /// The output rose above [`IdleSkip::QUIET_OUTPUT_PEAK`] since the input went quiet.
    pub rang: bool,
    /// Frames in a row the output stayed quiet since it last rang.
    pub quiet_out_frames: u32,
    /// Frames in a row the input stayed quiet.
    pub quiet_in_frames: u32,
}

impl IdleRing {
    /// Counts a block of `frames` input frames: quiet goes on, anything else starts over.
    pub fn input(&mut self, quiet: bool, frames: u32) {
        if quiet {
            self.quiet_in_frames = self.quiet_in_frames.saturating_add(frames);
        } else {
            *self = Self::default();
        }
    }

    /// Counts a block of `frames` output frames behind quiet input; `settled` when no sample
    /// of it is above [`IdleSkip::QUIET_OUTPUT_PEAK`] (a sample that is not a number is not).
    pub fn output(&mut self, settled: bool, frames: u32) {
        if settled {
            self.quiet_out_frames = self.quiet_out_frames.saturating_add(frames);
        } else {
            self.rang = true;
            self.quiet_out_frames = 0;
        }
    }
}

impl Default for IdleSkip {
    fn default() -> Self {
        Self::NEVER
    }
}

impl InsertDesc {
    /// An active insert without automation.
    pub fn new(id: InsertId, factory: ProcessorFactory, layout: BusLayout) -> Self {
        Self {
            id,
            source: InsertSource::Factory(factory),
            layout,
            bypass: false,
            param_lanes: Vec::new(),
            mix: 1.0,
            midi_channel: 0,
            midi_out: false,
            idle: IdleSkip::NEVER,
        }
    }

    /// An active insert without automation, running an instance lent by the application.
    pub fn with_instance(id: InsertId, instance: InsertInstance, layout: BusLayout) -> Self {
        Self {
            id,
            source: InsertSource::Instance(instance),
            layout,
            bypass: false,
            param_lanes: Vec::new(),
            mix: 1.0,
            midi_channel: 0,
            midi_out: false,
            idle: IdleSkip::NEVER,
        }
    }
}

impl fmt::Debug for InsertDesc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InsertDesc")
            .field("id", &self.id)
            .field("layout", &self.layout)
            .field("bypass", &self.bypass)
            .field("param_lanes", &self.param_lanes)
            .field("mix", &self.mix)
            .field("midi_channel", &self.midi_channel)
            .field("midi_out", &self.midi_out)
            .finish_non_exhaustive()
    }
}

/// One mixer node.
#[derive(Debug, Clone)]
pub struct TrackDesc {
    /// Identity.
    pub id: TrackId,
    /// Node kind.
    pub kind: TrackKind,
    /// Display name (diagnostics only).
    pub name: String,
    /// Fader gain (linear).
    pub volume: f32,
    /// Gain of the VCA faders the track is assigned to (linear, 1 = none; 0 when one of them
    /// is muted), applied behind the fader and its lane with the fader's smoothing. VCA nodes
    /// carry no audio; the project resolves the chain into this one value.
    pub vca_gain: f32,
    /// Volume lanes of the automated VCAs the track is assigned to, in the
    /// [`volume_lane`](Self::volume_lane) encoding (linear gain). Each one multiplies the
    /// track's signal per frame behind [`vca_gain`](Self::vca_gain), which then holds only the
    /// VCAs of the chain that are not automated. The lanes follow the transport like the
    /// track's own lanes (the value at the playhead while it stops) and play whatever the
    /// member's automation mode is: the VCA's own mode decides, and the caller leaves out a
    /// lane whose VCA does not play it. Empty (every 1.x project): no work, no change.
    pub vca_lanes: Vec<AutomationLane>,
    /// Balance pan (-1..=1).
    pub pan: f32,
    /// Muted: the track renders nothing (legacy: inserts stop, no tail).
    pub mute: bool,
    /// Soloed (sources only; buses and master are solo-safe).
    pub solo: bool,
    /// Solo safe (new in 2.0): another track's solo never silences this source
    /// track (a click or reference track). Buses and master are solo safe anyway. Its own
    /// mute still silences it. Live: [`TrackChange::SoloSafe`](crate::plan::TrackChange).
    pub solo_safe: bool,
    /// The track has no output (new in 2.0): the user detached it from the master. The routes
    /// carry the sound, so the caller leaves its output route out; the flag tells a stem render
    /// that the track's own signal is not part of the mix. Its sends and keys work as ever.
    pub no_output: bool,
    /// Dim-solo (new in 2.0): the linear gain this source track keeps while another track's
    /// solo would silence it, applied where the solo cuts (behind the inserts and the console,
    /// in front of the fader and the sends). 0, the default, is the ordinary solo: silence.
    pub solo_dim: f32,
    /// MIDI offset (new in 2.0) in milliseconds, `-100..=100` (clamped; non-finite
    /// reads 0): the track's MIDI clips play this much later (negative: earlier), the events
    /// to its inserts and to an external MIDI port alike. Pattern lanes are not moved. Live:
    /// [`TrackChange::MidiOffset`](crate::plan::TrackChange). 0 (every 1.x project): no change.
    pub midi_offset_ms: f32,
    /// The track plays hardware over an external MIDI port: plug-in delay
    /// compensation delays the whole track (its MIDI to the port included) instead of its
    /// audio at the sum, so a synth heard straight from the hardware lines up with the
    /// plug-in latency of the session too. The track's output is still aligned.
    pub external_midi: bool,
    /// Hardware latency (new in 2.0) in milliseconds, `0..=500` (clamped; non-finite
    /// reads 0): the round trip of outboard gear the track's audio passes (a hardware insert,
    /// an outboard return, an external instrument). Delay compensation counts it like the
    /// latency an insert reports: the track's output is taken as this much later and the
    /// other paths are delayed to match, so the track is heard this much earlier against
    /// them, live and in offline renders. On a track with an external instrument insert it
    /// adds to that insert's own offset (its
    /// [`measured_offset_frames`](crate::external_instrument::ExternalInstrumentConfig::measured_offset_frames)
    /// and [`manual_offset_ms`](crate::external_instrument::ExternalInstrumentConfig::manual_offset_ms));
    /// it does not replace them. Live:
    /// [`TrackChange::HardwareLatency`](crate::plan::TrackChange::HardwareLatency) through
    /// [`SessionDesc::apply_plan_change`]. 0 (every 1.x project): no change.
    pub hardware_latency_ms: f32,
    /// Mono switch: `(L + R) / 2` on both channels before the fader.
    pub mono: bool,
    /// Input monitoring: the device input channels heard through this track. The input (after
    /// the input mixer, when one is attached) is added to the track's input in front of its
    /// inserts, fader and routes, in real-time plans only.
    pub input_monitor: Option<InputMonitor>,
    /// Sends into the session's cue mixes (real-time plans only).
    pub cue_sends: Vec<CueSendDesc>,
    /// How the track's instrument takes MPE; `None` passes its MIDI on unchanged.
    pub mpe: Option<MpeSlotDesc>,
    /// MIDI controllers in the track's MIDI stream (clips, patterns and live input, behind
    /// the MIDI FX chain) that move parameters of its inserts. The controller message stays
    /// in the stream; the parameter gets an event at the start of a segment whenever its value
    /// changed. Mappings of inserts that are not on the track are left out.
    pub remote_mappings: Vec<RemoteMappingDesc>,
    /// Host trim and level matching around inserts of this track (legacy host levels): the
    /// input trim in front of the insert, the matched gain and the output trim behind it.
    /// Slots of the track's pattern mixer chains ([`TrackDesc::pattern_chains`]) take theirs
    /// from here too, by insert id.
    pub insert_levels: Vec<InsertLevelsDesc>,
    /// Inserts of this track with a sidechain key of their own: the average of their sources'
    /// signals behind the fader, on
    /// their key input. Such an insert does not hear the sidechain routes into the track
    /// ([`RouteKind::Sidechain`]), which key every other insert with a key input and the
    /// console's compressor. Keys of inserts that are not on the track or have no key input are
    /// left out; at most [`MAX_INSERT_KEYS`].
    pub insert_keys: Vec<InsertKeyDesc>,
    /// Automation of the slot mix and the slot switch of inserts of this track. While the
    /// transport rolls, the lane value at the start of each segment replaces the slot's mix
    /// or switches the insert on or off; when it stops, the last value stays until the next
    /// plan. Both changes cross-fade over the segment. An insert with a switch lane keeps its
    /// latency in the track's delay compensation whether it is on or off: switched off, the
    /// signal passes it delayed by that latency and the processor is not run (it is reset
    /// when it comes back), so the track stays aligned with the rest of the mix.
    pub insert_slot_lanes: Vec<InsertSlotLanesDesc>,
    /// The insert chain's own levels: a gain in front of the first insert (0..=8), a gain behind
    /// the last one
    /// (0..=8) and the wet share of the chain's output against the track's signal before the
    /// chain (0..=1, the dry copy held back by the chain's latency). 1, 1, 1 by default.
    pub chain_levels: ChainLevels,
    /// The Advanced Mixer's console stages ([`crate::console`]): input stage in front of the
    /// inserts (behind the instrument on an instrument track), EQ and dynamics behind them.
    /// `None`: no stage, no state, no work. Its trim is applied on top of
    /// [`chain_levels`](Self::chain_levels)' input gain, so a caller that maps one gain to the
    /// trim leaves the other at 1.
    pub console: Option<crate::console::ConsoleDesc>,
    /// The volume gate ([`crate::volume_gate`]) behind the console, before the fader and every
    /// send. `None` (every project before 2.0): no gate, no state, no work.
    pub volume_gate: Option<crate::volume_gate::VolumeGateDesc>,
    /// The master bus stage ([`crate::master_stage`]): glue compressor and width
    /// behind the console, a true-peak limiter behind the fader and the VCAs. Honoured on the
    /// master track only. `None` (every 1.x project): no stage, no state, no work.
    pub master_stage: Option<MasterStageDesc>,
    /// Host volume and pitch of the track's instrument (its first insert): the notes going in
    /// are transposed, the volume applies behind the instrument and its output trim.
    pub instrument_host: Option<InstrumentHost>,
    /// Inserts behind the first that hold an instrument too (legacy: every slot prepared as
    /// an instrument, a plug-in that declares itself one or takes no audio input). Each one
    /// is an instrument for the engine: it hears the track's MIDI through its own channel,
    /// adapted to its own MPE handling and transposed by its own host pitch; its host volume
    /// applies behind it, it has no wet/dry mix and it is never left out while quiet; its
    /// MIDI output does not replace the track's MIDI when it adapts or transposes. Entries for
    /// the first insert or for inserts not on the track are ignored (the first insert's are
    /// [`mpe`](Self::mpe) and [`instrument_host`](Self::instrument_host)). Each has its own host volume and
    /// pitch automation ([`InsertInstrumentDesc::volume_lane`] and `pitch_lane`).
    pub insert_instruments: Vec<InsertInstrumentDesc>,
    /// The scales of the track's instruments: its first insert, the
    /// [`insert_instruments`](Self::insert_instruments) and the
    /// [`lane_instruments`](Self::lane_instruments). One that is not named plays 12-tone equal.
    pub tunings: Vec<InstrumentTuning>,
    /// Automation of the instrument's host volume, in the legacy lane encoding
    /// ([`volume_from_lane`](crate::plan::volume_from_lane): 0 is silence, else `-60..=12` dB).
    /// While the transport rolls its value at the start of each segment replaces the volume.
    pub instrument_volume_lane: Option<AutomationLane>,
    /// Automation of the instrument's host pitch
    /// ([`pitch_from_lane`](crate::plan::pitch_from_lane): `-24..=24` semitones).
    pub instrument_pitch_lane: Option<AutomationLane>,
    /// The track is being monitored live without an [`input_monitor`](Self::input_monitor)
    /// (legacy: an armed instrument track). A track with an input monitor counts as monitored
    /// by itself. While [`SessionDesc::reduced_latency_monitoring`] is on, the audio routes of
    /// a monitored track skip plug-in delay compensation in real-time plans (the performer
    /// hears the track without the delay other tracks' plug-ins would add; the rest of the mix
    /// stays aligned). Offline renders always compensate. Switching it cross-fades the route
    /// over 256 frames.
    pub monitor_uncompensated: bool,
    /// Automation mode of the track's lanes. Off plays none of them. Touch, Latch and Write
    /// write the fader and the pan lane while the transport rolls, in real-time plans (a
    /// render plays the lanes back): the fader and pan follow a lane that is read and are
    /// recorded into a lane that is written; the written points reach the project through
    /// [`SessionDesc::automation_write`].
    pub automation_mode: AutomationMode,
    /// Volume automation (linear gain values, replaces `volume` while it has points).
    pub volume_lane: Option<AutomationLane>,
    /// Pan automation (-1..=1, replaces `pan` while it has points).
    pub pan_lane: Option<AutomationLane>,
    /// Track pitch bend and vibrato lanes (legacy reserved slot `-2`, [`crate::track_pitch`]):
    /// a pitch stage on the chain's output, played while the transport rolls and the
    /// automation mode is not Off. Empty (no lane with points): no stage, no work.
    pub track_pitch: crate::track_pitch::TrackPitchLanes,
    /// Insert chain in processing order.
    pub inserts: Vec<InsertDesc>,
    /// The track is frozen: it plays this render in place of its own content (see
    /// [`FrozenTrack`]). The content stays on the track, so unfreezing is setting this to
    /// `None`.
    pub frozen: Option<FrozenTrack>,
    /// The track is deactivated: its inserts leave the plan (a lent
    /// [`InsertInstance`] goes back to the application with its state; an engine-made one, a
    /// [`InsertSource::Factory`] insert or lane instrument, parks with the
    /// [`SessionCompiler`](crate::SessionCompiler) as it is, unreleased), its clips and inputs
    /// do not play, it sends nothing, and mute and solo changes have no effect on it; only its
    /// silent place in the routing stays. Everything stays on the description, so activating
    /// is setting this back to `false` and sending the session again
    /// ([`SessionDesc::set_deactivated`]): the same compiler lends the parked processors back
    /// with their state. As with a lent instance, collect the engine's garbage before that
    /// compile (the plan the processors ran in has to come back first); until then it fails
    /// with [`CompileError::InstanceMissing`](crate::plan::CompileError::InstanceMissing).
    /// Wins over [`frozen`](Self::frozen). Ignored on the master.
    pub deactivated: bool,
    /// Audio clips (audio tracks).
    pub audio_clips: Vec<AudioClipDesc>,
    /// MIDI clips (instrument tracks; events go to the first insert).
    pub midi_clips: Vec<MidiClipDesc>,
    /// Pattern clips (Song mode) of [`SessionDesc::patterns`], on source tracks: sampler and
    /// synth lanes add their audio to the track, plug-in lane MIDI goes to the first insert.
    pub pattern_clips: Vec<PatternClipRef>,
    /// Effect chains of audio clips ([`ClipChainDesc::clip`] is the index into
    /// [`audio_clips`](Self::audio_clips)).
    pub clip_chains: Vec<ClipChainDesc>,
    /// Effect chains of MIDI clips on an instrument track ([`ClipChainDesc::clip`] is the
    /// index into [`midi_clips`](Self::midi_clips)). Such a chain processes the output of the
    /// track's instrument (the first insert) in front of the remaining inserts while its clip
    /// plays; when no chained clip plays, the chain of the clip that ended last keeps running
    /// for [`MIDI_CLIP_CHAIN_TAIL_SECONDS`].
    /// The chain of a muted clip does not run.
    pub midi_clip_chains: Vec<ClipChainDesc>,
    /// The MIDI FX chain of an instrument track: it rewrites the merged MIDI going to the
    /// first insert (MIDI clips and the plug-in lanes of pattern clips that are not hosted),
    /// every block, whether the transport runs or not. On a locate the chain releases what it
    /// holds.
    pub midi_fx: Option<MidiFxInstance>,
    /// An auxiliary output of another track's instrument, added to this track's input in
    /// front of its inserts, fader and routes. The bus leaves the instrument before the
    /// source track's other inserts, mute and fader; plug-in delay is compensated. The tap
    /// counts as a route from the source track (a cycle is an error).
    pub aux_output_tap: Option<AuxOutputTap>,
    /// Where this track's MIDI goes instead of its own inserts (several
    /// tracks play parts of one multi-timbral instrument). The track's whole stream as its
    /// first insert would hear it (clips, pattern lanes, live input, after its MIDI FX chain)
    /// is sent on [`MidiTargetDesc::channel`] to the target track, in the same block, where it
    /// joins the target's stream behind the target's own MIDI FX chain. The track's own inserts
    /// then hear no MIDI. The route orders the target behind this track. It is ignored when
    /// either track is not an instrument track, the target is missing, this track itself or
    /// sends MIDI on, or another route already leads from the target back to this track (it
    /// would close a cycle); the track then plays its MIDI itself.
    pub midi_target: Option<MidiTargetDesc>,
    /// Where the MIDI that one insert of this track sends out goes besides the inserts behind
    /// it (a drum machine, an arpeggiator or an audio-to-MIDI plug-in playing another track's
    /// instrument). The insert's events, on the channels it sent them on, join the target
    /// track's stream in the same block, behind the target's own MIDI FX chain, held back by
    /// the latency behind the insert. Parameters and SysEx are not sent. The route orders the
    /// target behind this track. When the insert stops playing (bypassed, suspended, switched
    /// off, failed) the notes it still held on the target are let go. It is ignored when the
    /// insert is not on this track or bypassed, when this track has a
    /// [`midi_target`](Self::midi_target), when the target is missing, no instrument track,
    /// this track itself or sends its own MIDI on, or when another route already leads from
    /// the target back to this track (it would close a cycle).
    pub midi_port: Option<MidiPortDesc>,
    /// Gain and pan envelopes of audio clips ([`ClipEnvelopeDesc::clip`] is the index into
    /// [`audio_clips`](Self::audio_clips)).
    pub clip_envelopes: Vec<ClipEnvelopeDesc>,
    /// Insert chains of the pattern mixer channels of the patterns this track plays.
    pub pattern_chains: Vec<PatternChainDesc>,
    /// Console stages of pattern mixer channels of the patterns this track plays (the
    /// Advanced Pattern Mixer); one per pattern and channel, later duplicates and channels
    /// past the last are left out. Empty (every 1.x project): no state, no work.
    pub pattern_consoles: Vec<PatternConsoleDesc>,
    /// Editor wake flags of the track's instruments ([`WakeSource`], asked for after the
    /// plan created or kept them): when an editor queues a note (a pad, an on-screen
    /// keyboard) the engine runs the session on the next block even while it rests, so the
    /// instrument plays it. Lane instruments use [`LaneInstrumentDesc::wake`] instead.
    pub editor_wakes: Vec<EditorWake>,
    /// Instruments of plug-in lanes of the patterns this track plays, hosted by the pattern
    /// player (see [`crate::pattern::LaneHost`]). A plug-in lane without one sends its MIDI
    /// to the first insert.
    pub lane_instruments: Vec<LaneInstrumentDesc>,
}

/// How long the effect chain of a MIDI clip keeps processing its track after the clip ended
/// (the effect's tail), in seconds.
pub const MIDI_CLIP_CHAIN_TAIL_SECONDS: f64 = 6.0;

/// Levels of a track's whole insert chain ([`TrackDesc::chain_levels`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChainLevels {
    /// Linear gain in front of the chain (0..=8).
    pub input_gain: f32,
    /// Linear gain behind the chain, before the mix (0..=8).
    pub output_gain: f32,
    /// Wet share 0..=1 of the chain output against the signal that entered it.
    pub mix: f32,
}

impl Default for ChainLevels {
    fn default() -> Self {
        Self {
            input_gain: 1.0,
            output_gain: 1.0,
            mix: 1.0,
        }
    }
}

/// An audio clip's own effect chain: it processes the clip's audio alone (after the clip's
/// gain, fades, envelopes and sampler modulation) before the clip joins the track, so it runs
/// in front of the track's inserts and only while the clip plays (1.x: the chain's tail ends with
/// the clip).
///
/// The inserts are created, kept across plan swaps and retired like track inserts; their ids
/// share the id space of all inserts. Their latency is not compensated. Their parameter lanes
/// ([`InsertDesc::param_lanes`]) and the slot lanes in [`ClipChainDesc::slot_lanes`] are read
/// at the timeline beat (legacy clip automation) and never written.
#[derive(Debug, Clone)]
pub struct ClipChainDesc {
    /// Index of the clip in the track's audio clips (MIDI clips for
    /// [`TrackDesc::midi_clip_chains`]).
    pub clip: usize,
    /// The chain's processors in order (`bypass` skips one).
    pub inserts: Vec<InsertDesc>,
    /// The whole chain is switched off: the clip plays dry and no processor is created.
    pub bypassed: bool,
    /// Wet share 0..=1 of the chain output against the clip's dry signal.
    pub mix: f32,
    /// Linear gain in front of the chain (0..=8).
    pub input_gain: f32,
    /// Linear gain behind the chain, before the mix (0..=8).
    pub output_gain: f32,
    /// Automation of the mix and the switch of the chain's slots (legacy lane parameters -100
    /// and -101 of clip automation), as [`TrackDesc::insert_slot_lanes`] does for track
    /// inserts.
    pub slot_lanes: Vec<InsertSlotLanesDesc>,
}

/// The insert chain of one pattern mixer channel as the pattern plays on a track: it processes
/// the summed audio of everything routed to the channel, in front of the channel's EQ, fader
/// and sends. Input gain, the inserts in order, output
/// gain, then the mix against the dry signal.
///
/// The inserts are created, kept across plan swaps and retired like track inserts; their ids
/// share the id space of all inserts. Their latency is not compensated (as in the legacy
/// pattern mixer) and their parameters are not automated; the mix and switch of a slot follow
/// [`slot_lanes`](Self::slot_lanes) in Song mode.
#[derive(Debug, Clone)]
pub struct PatternChainDesc {
    /// Pattern number.
    pub pattern: u16,
    /// Mixer channel, `0..MIXER_CHANNELS` (0 is the pattern's master; 1.x has `0..=32`).
    pub channel: u8,
    /// The chain's processors in order (`bypass` skips one).
    pub inserts: Vec<InsertDesc>,
    /// The whole chain is switched off: no processor is created.
    pub bypassed: bool,
    /// Wet share 0..=1 of the chain output against the dry signal.
    pub mix: f32,
    /// Linear gain in front of the chain (0..=8).
    pub input_gain: f32,
    /// Linear gain behind the chain, before the mix (0..=8).
    pub output_gain: f32,
    /// Mix and switch lanes of the chain's slots, read at the timeline beat of the track that
    /// plays the pattern while the arrangement plays (Song mode); in Pattern mode a slot keeps
    /// its saved state.
    pub slot_lanes: Vec<InsertSlotLanesDesc>,
    /// Sidechain keys of the chain's slots (of a pattern slot):
    /// per insert, other channels of the same pattern mixer (`1..MIXER_CHANNELS`) whose
    /// outputs, averaged, are the insert's key input. A source that is off (disabled, muted, or not soloed while
    /// another channel is) still counts, as silence; the channel itself and numbers outside
    /// `1..MIXER_CHANNELS` are ignored. An insert without a key
    /// input bus ignores its sources. The sources must also be in the channel's
    /// [`MixerChannelDesc::sidechain_sources`](crate::pattern::MixerChannelDesc::sidechain_sources),
    /// which puts them before the channel in the processing order.
    pub keys: Vec<(InsertId, Vec<u8>)>,
}

/// The Advanced Mixer's console stages ([`crate::console`]) on one pattern mixer channel: the
/// input stage in front of the channel's insert chain, EQ and dynamics behind it, then the
/// channel's own EQ, fader, pan and sends as before. A channel with a console is processed
/// like a channel with a chain (while it is fed or its chain rings). The compressor's key is
/// the channel's own signal unless it is `keyed`; then it is what [`SessionDesc::cross_keys`]
/// name for the channel ([`KeyTarget::PatternConsole`]).
#[derive(Debug, Clone)]
pub struct PatternConsoleDesc {
    /// Pattern number.
    pub pattern: u16,
    /// Mixer channel, `0..MIXER_CHANNELS` (0 is the pattern's master; 1.x has `0..=32`).
    pub channel: u8,
    /// The stages.
    pub console: crate::console::ConsoleDesc,
    /// The volume gate behind the stages, as on tracks ([`TrackDesc::volume_gate`]). In
    /// Pattern mode it follows the pattern's own beats.
    pub volume_gate: Option<crate::volume_gate::VolumeGateDesc>,
}

/// The instrument of one plug-in lane, run inside the pattern player: the lane's MIDI goes in,
/// the sound goes into the lane's channel of the pattern mixer.
#[derive(Clone)]
pub struct LaneInstrumentDesc {
    /// Identity across plan swaps (the running instance is kept while the id stays); unique
    /// among all inserts and lane instruments of the session.
    pub id: InsertId,
    /// Generator id of the lane ([`crate::pattern::LaneSourceDesc::Plugin`]).
    pub generator: u16,
    /// Creates the instrument (off the audio thread).
    pub factory: ProcessorFactory,
    /// A lent instance (hosted plug-ins, see [`InsertInstance`]): when set, `factory` is not
    /// called; the compiler takes the instrument from here and the engine puts it back when
    /// the lane instrument leaves the session.
    pub instance: Option<InsertInstance>,
    /// Layout the instrument is prepared with.
    pub layout: BusLayout,
    /// Linear gain on the instrument's output, before the pattern mixer channel.
    pub gain: f32,
    /// The flag the instrument raises when its editor queues events outside the lane's (a
    /// preview, an on-screen keyboard): a sleeping lane instrument runs again to play them.
    /// Asked for after the instrument is created or kept from the running plan. `None`: only
    /// the lane's events wake it.
    pub wake: Option<WakeSource>,
    /// How the instrument takes MPE, as [`TrackDesc::mpe`] for a track's instrument: the
    /// lane's member-channel expression is adapted the same way. `None`: passed unchanged
    /// (stock instruments, plug-ins MIDI does not reach as channel messages).
    pub mpe: Option<MpeSlotDesc>,
}

impl core::fmt::Debug for LaneInstrumentDesc {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LaneInstrumentDesc")
            .field("id", &self.id)
            .field("generator", &self.generator)
            .field("gain", &self.gain)
            .finish_non_exhaustive()
    }
}

impl TrackDesc {
    /// A track with unity gain, centre pan and nothing on it.
    pub fn new(id: TrackId, kind: TrackKind, name: impl Into<String>) -> Self {
        Self {
            id,
            kind,
            name: name.into(),
            volume: 1.0,
            vca_gain: 1.0,
            vca_lanes: Vec::new(),
            pan: 0.0,
            mute: false,
            solo: false,
            solo_safe: false,
            no_output: false,
            solo_dim: 0.0,
            midi_offset_ms: 0.0,
            external_midi: false,
            hardware_latency_ms: 0.0,
            mono: false,
            monitor_uncompensated: false,
            automation_mode: AutomationMode::Read,
            volume_lane: None,
            pan_lane: None,
            track_pitch: crate::track_pitch::TrackPitchLanes::default(),
            inserts: Vec::new(),
            frozen: None,
            deactivated: false,
            audio_clips: Vec::new(),
            midi_clips: Vec::new(),
            pattern_clips: Vec::new(),
            clip_chains: Vec::new(),
            midi_clip_chains: Vec::new(),
            midi_fx: None,
            aux_output_tap: None,
            midi_target: None,
            midi_port: None,
            input_monitor: None,
            cue_sends: Vec::new(),
            mpe: None,
            remote_mappings: Vec::new(),
            insert_levels: Vec::new(),
            insert_keys: Vec::new(),
            insert_slot_lanes: Vec::new(),
            chain_levels: ChainLevels::default(),
            console: None,
            volume_gate: None,
            master_stage: None,
            instrument_host: None,
            insert_instruments: Vec::new(),
            tunings: Vec::new(),
            instrument_volume_lane: None,
            instrument_pitch_lane: None,
            clip_envelopes: Vec::new(),
            lane_instruments: Vec::new(),
            pattern_chains: Vec::new(),
            pattern_consoles: Vec::new(),
            editor_wakes: Vec::new(),
        }
    }

    /// Where the track's own content ends, in beats: the latest end of its audio, MIDI and
    /// pattern clips, muted ones left out (0 for a track without content). A freeze renders
    /// from the project start to here, then the tail
    /// ([`RenderTail`](crate::render::RenderTail)).
    #[must_use]
    pub fn content_end_beats(&self) -> f64 {
        let audio = self
            .audio_clips
            .iter()
            .filter(|c| !c.params.muted)
            .map(|c| c.params.start_beat + c.params.length_beats);
        let midi = self
            .midi_clips
            .iter()
            .filter(|c| !c.muted)
            .map(|c| c.start_beats + c.length_beats);
        let pattern = self
            .pattern_clips
            .iter()
            .map(|c| c.start_beats + c.length_beats);
        audio
            .chain(midi)
            .chain(pattern)
            .filter(|end| end.is_finite())
            .fold(0.0, f64::max)
    }

    /// The key bus `insert` hears: 0 is the track's own, which every sidechain route into the
    /// track feeds, the others belong to the inserts of [`TrackDesc::insert_keys`] in order.
    pub(crate) fn key_bus(&self, insert: InsertId) -> usize {
        self.insert_keys
            .iter()
            .position(|k| k.insert == insert)
            .map_or(0, |i| i + 1)
    }

    /// What a deactivated track plays ([`TrackDesc::deactivated`]): the same id, kind and name,
    /// muted, with no inserts, clips, inputs or sends. `None` for an active track or the master.
    pub(crate) fn played_deactivated(&self) -> Option<Self> {
        if !self.deactivated || self.kind == TrackKind::Master {
            return None;
        }
        let mut track = Self::new(self.id, self.kind, self.name.clone());
        track.mute = true;
        track.solo_safe = true;
        track.deactivated = true;
        track.no_output = self.no_output;
        Some(track)
    }

    /// Whether this track's MIDI, or that of one of its inserts, plays `to`: the rules of the
    /// plan's MIDI routes, short of the cycles it leaves out.
    fn sends_midi_to(&self, to: &Self) -> bool {
        if to.id == self.id || to.kind != TrackKind::Instrument || to.midi_target.is_some() {
            return false;
        }
        if let Some(target) = self.midi_target {
            return self.kind == TrackKind::Instrument && target.track == to.id;
        }
        self.midi_port.is_some_and(|port| {
            port.track == to.id
                && self.inserts.iter().any(|insert| {
                    insert.id == port.insert
                        && (!insert.bypass
                            || self.insert_slot_lanes.iter().any(|l| l.insert == insert.id))
                })
        })
    }

    /// The track as a frozen track plays: the render from the project start in place of
    /// clips, instrument, inserts and track MIDI; fader, pan, their lanes, VCAs, mute, solo,
    /// mono, hardware latency, cue sends and the routes stay. `None` when the track is not
    /// frozen.
    ///
    /// The render is the pre-fader signal ([`RenderTarget::Freeze`](crate::plan::RenderTarget)),
    /// so everything behind that tap is carried and everything in front of it is in the file.
    /// Every field is named below: a new one does not compile until it is put on one side.
    pub(crate) fn played_frozen(&self, tempo: &TempoMap) -> Option<Self> {
        let Self {
            id,
            kind,
            name,
            // Behind the tap: carried.
            volume,
            vca_gain,
            vca_lanes,
            pan,
            mute,
            solo,
            solo_safe,
            no_output,
            solo_dim,
            mono,
            automation_mode,
            volume_lane,
            pan_lane,
            cue_sends,
            // The render is taken with it (its first frame is this much into the timeline):
            // carried, and the render starts that much later (below).
            hardware_latency_ms,
            frozen,
            // The content and what processes it in front of the tap: in the render.
            midi_offset_ms: _,
            mpe: _,
            remote_mappings: _,
            insert_keys: _,
            insert_levels: _,
            insert_slot_lanes: _,
            chain_levels: _,
            console: _,
            volume_gate: _,
            instrument_host: _,
            insert_instruments: _,
            instrument_volume_lane: _,
            instrument_pitch_lane: _,
            track_pitch: _,
            tunings: _,
            inserts: _,
            audio_clips: _,
            midi_clips: _,
            pattern_clips: _,
            clip_chains: _,
            midi_clip_chains: _,
            midi_fx: _,
            clip_envelopes: _,
            pattern_chains: _,
            pattern_consoles: _,
            lane_instruments: _,
            // The render was taken with the hardware's delay compensated, and it sends no MIDI
            // that would have to leave early: its audio is aligned at the sum like any other.
            external_midi: _,
            // Live input and editors play the instrument and the inserts, which do not run.
            input_monitor: _,
            monitor_uncompensated: _,
            editor_wakes: _,
            // Honoured on the master only, which does not freeze.
            master_stage: _,
            // Links to other tracks that a render cannot hold: a track with one that plays is
            // not replaced ([`SessionDesc::freeze_breaks_link`]); one that does not play has
            // nothing to carry.
            aux_output_tap: _,
            midi_target: _,
            midi_port: _,
            // A deactivated track is replaced by its silent stand-in first.
            deactivated: _,
        } = self;
        let frozen = frozen.as_ref()?;
        let info = frozen.source.info();
        // The file plays sample for sample. A freeze render leaves out the plan's latency, the
        // track's hardware latency with it, so frame 0 is the timeline sample of that latency:
        // the clip starts there and the carried latency plays it as early as the live track.
        // Lanes, cue sends and loops then read the timeline the live track reads.
        let offset = f64::from(crate::plan::hardware_latency_frames(
            *hardware_latency_ms,
            tempo.sample_rate(),
        ));
        #[allow(clippy::cast_precision_loss, reason = "frame count to beats")]
        let frames = info.frames as f64 * tempo.sample_rate() / info.sample_rate.max(1.0);
        let start_beat = if offset > 0.0 {
            tempo.samples_to_beats_f64(offset)
        } else {
            0.0
        };
        let mut track = Self::new(*id, *kind, name.clone());
        track.volume = *volume;
        track.vca_gain = *vca_gain;
        track.vca_lanes.clone_from(vca_lanes);
        track.pan = *pan;
        track.mute = *mute;
        track.solo = *solo;
        track.solo_safe = *solo_safe;
        track.no_output = *no_output;
        track.solo_dim = *solo_dim;
        track.mono = *mono;
        track.automation_mode = *automation_mode;
        track.volume_lane.clone_from(volume_lane);
        track.pan_lane.clone_from(pan_lane);
        track.cue_sends.clone_from(cue_sends);
        track.hardware_latency_ms = *hardware_latency_ms;
        track.audio_clips.push(AudioClipDesc {
            params: AudioClipParams {
                start_beat,
                length_beats: tempo.samples_to_beats_f64(offset + frames) - start_beat,
                min_fade_in_seconds: 0.0,
                min_fade_out_seconds: 0.0,
                source_has_rendered_boundary_fades: true,
                pitch_enabled: false,
                ..AudioClipParams::default()
            },
            source: Arc::clone(&frozen.source),
        });
        Some(track)
    }
}

/// The render a frozen track plays (legacy track freeze): the track's pre-fader signal after
/// its inserts, from the project start, at the engine's sample rate. Render it with
/// [`crate::RenderTarget::Freeze`] and [`crate::render::render_offline_with_tail`].
#[derive(Clone)]
pub struct FrozenTrack {
    /// The rendered audio; frame 0 is timeline sample 0, or the sample of the track's
    /// [`hardware_latency_ms`](TrackDesc::hardware_latency_ms) when it has one (a render
    /// leaves the plan's latency out).
    pub source: Arc<dyn ClipSource>,
}

impl fmt::Debug for FrozenTrack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrozenTrack")
            .field("source", &self.source.info())
            .finish()
    }
}

/// A whole mixer session.
#[derive(Debug, Clone)]
pub struct SessionDesc {
    /// Every node, including exactly one [`TrackKind::Master`].
    pub tracks: Vec<TrackDesc>,
    /// Connections. A node without an enabled outgoing audio route is not heard (legacy: the
    /// exact route list replaces the graph; the project adapter adds the legacy master routes).
    pub routes: Vec<RouteDesc>,
    /// The pattern set the tracks' [`TrackDesc::pattern_clips`] refer to (built off the audio
    /// thread with [`PatternSetSnapshot::build`]; shared by every plan compiled from it).
    pub patterns: Option<Arc<PatternSetSnapshot>>,
    /// Where Pattern mode plays the active pattern
    /// ([`Command::SetActivePattern`](crate::protocol::Command::SetActivePattern)): the direct input of
    /// this source track, in front of its inserts (legacy: the monitored or armed pattern
    /// track), or the master bus when `None` or when the id is
    /// not a source track of the session. Lane instruments and pattern mixer chains of that
    /// track (or of the master) play the pattern's plug-in lanes and channel effects.
    pub pattern_target: Option<TrackId>,
    /// The cue mixes (up to four; missing ones are off): extra mixes built from the tracks'
    /// [`cue_sends`](TrackDesc::cue_sends) and added to hardware outputs of their own, in
    /// real-time plans only.
    pub cue_mixes: Vec<CueMixDesc>,
    /// The user's "reduced latency monitoring" setting (on by default): live-monitored tracks (an
    /// [`input_monitor`](TrackDesc::input_monitor), or
    /// [`monitor_uncompensated`](TrackDesc::monitor_uncompensated)) skip plug-in delay
    /// compensation in real-time plans. Off, every track stays compensated.
    pub reduced_latency_monitoring: bool,
    /// Automation writing: the controls the user holds (Touch and Latch) and the log the
    /// written steps go to ([`crate::automation_write`]). Without it Touch and Latch only
    /// see a control that moves, and nothing is logged.
    pub automation_write: Option<AutomationWrite>,
    /// The modulation sources and what they move ([`crate::modulation`]): faders, pans and
    /// insert parameters.
    pub modulation: ModulationDesc,
    /// Send level automation ([`SendLaneDesc`]). Empty in 1.x projects (legacy has none).
    pub send_lanes: Vec<SendLaneDesc>,
    /// Hosted plug-ins' host edit flags (`host_edit_wake` of the plug-in host crate): raised when a
    /// parameter edit waits for a processed block to reach the plug-in's audio side. A raised
    /// one runs a resting graph for a short hold ([`crate::engine::IDLE_NUDGE_SECONDS`]), so
    /// an edit made while stopped reaches the plug-in (and its saved state); the engine
    /// clears it.
    pub host_edit_wakes: Vec<Arc<AtomicBool>>,
    /// Sidechain keys between pattern mixer channels of different patterns and between them and
    /// tracks. Empty in every session without one, which then plays as before.
    pub cross_keys: Vec<CrossKeyDesc>,
    /// Sends between the pattern mixers and the track mixer.
    pub cross_sends: Vec<CrossSendDesc>,
}

/// Automation of a send: the level of the enabled audio routes from `source` to
/// `destination`. While the lane has points its value replaces the routes' stored
/// [`RouteDesc::gain`], read for every sample on the source's timeline (plug-in delay
/// compensation included); without points, or without such a route, it does nothing.
/// Values are linear gains like the route gain (1 = 0 dB), clamped to the route gain range.
#[derive(Debug, Clone)]
pub struct SendLaneDesc {
    /// Track the send leaves.
    pub source: TrackId,
    /// Track (bus) it feeds.
    pub destination: TrackId,
    /// The send level over the timeline.
    pub lane: AutomationLane,
}

impl Default for SessionDesc {
    fn default() -> Self {
        Self {
            tracks: Vec::new(),
            routes: Vec::new(),
            patterns: None,
            pattern_target: None,
            cue_mixes: Vec::new(),
            reduced_latency_monitoring: true,
            automation_write: None,
            modulation: ModulationDesc::default(),
            send_lanes: Vec::new(),
            host_edit_wakes: Vec::new(),
            cross_keys: Vec::new(),
            cross_sends: Vec::new(),
        }
    }
}

impl SessionDesc {
    /// A session with only a master bus (id 0).
    pub fn with_master() -> Self {
        Self {
            tracks: vec![TrackDesc::new(TrackId(0), TrackKind::Master, "Master")],
            ..Self::default()
        }
    }

    /// The master track id, if present.
    pub fn master_id(&self) -> Option<TrackId> {
        self.tracks
            .iter()
            .find(|t| t.kind == TrackKind::Master)
            .map(|t| t.id)
    }

    /// Freezes `track` on `frozen` (it plays the render in place of its content, which stays on
    /// the track) or, with `None`, lets it play live again.
    ///
    /// Returns false (and changes nothing) when the track is not in the session.
    pub fn set_frozen(&mut self, track: TrackId, frozen: Option<FrozenTrack>) -> bool {
        let Some(desc) = self.tracks.iter_mut().find(|t| t.id == track) else {
            return false;
        };
        desc.frozen = frozen;
        true
    }

    /// Deactivates (`true`) or activates `track` ([`TrackDesc::deactivated`]); compile and send
    /// the session for it to take effect. Returns false (and changes nothing) when the track is
    /// not in the session or is the master.
    pub fn set_deactivated(&mut self, track: TrackId, deactivated: bool) -> bool {
        let Some(desc) = self
            .tracks
            .iter_mut()
            .find(|t| t.id == track && t.kind != TrackKind::Master)
        else {
            return false;
        };
        desc.deactivated = deactivated;
        true
    }

    /// Applies a track change that needs a new plan to the description (today
    /// [`TrackChange::HardwareLatency`](crate::plan::TrackChange::HardwareLatency), clamped
    /// as [`TrackDesc::hardware_latency_ms`]). Returns `true` when the session changed: compile
    /// it and send the plan, and the delay compensation follows. `false` for an unknown track,
    /// an unchanged value, or a change the audio thread applies itself (send that one with
    /// [`Command::SetTrack`](crate::protocol::Command::SetTrack)). Control thread.
    pub fn apply_plan_change(&mut self, track: TrackId, change: crate::plan::TrackChange) -> bool {
        let crate::plan::TrackChange::HardwareLatency(ms) = change else {
            return false;
        };
        let Some(desc) = self.tracks.iter_mut().find(|t| t.id == track) else {
            return false;
        };
        let ms = if ms.is_finite() {
            ms.clamp(0.0, crate::plan::HARDWARE_LATENCY_MAX_MS)
        } else {
            0.0
        };
        if desc.hardware_latency_ms.to_bits() == ms.to_bits() {
            return false;
        }
        desc.hardware_latency_ms = ms;
        true
    }

    /// The session needs [`playing_frozen`](Self::playing_frozen) to be played.
    pub(crate) fn has_stand_ins(&self) -> bool {
        self.tracks
            .iter()
            .any(|t| t.frozen.is_some() || (t.deactivated && t.kind != TrackKind::Master))
    }

    /// Whether a freeze of `track` would silence something: a freeze renders the track alone
    /// and holds its main output, so what the track gives another channel, or takes from one in
    /// front of its inserts, is lost. True when
    ///
    /// * another channel plays an auxiliary output its instrument has
    ///   ([`TrackDesc::aux_output_tap`]), or the track plays one itself;
    /// * its MIDI plays another instrument track, or another track's MIDI plays it
    ///   ([`TrackDesc::midi_target`], [`TrackDesc::midi_port`]);
    /// * it plays a pattern (a clip that is not muted) one of whose mixer channels keys or
    ///   sends across ([`CrossKeyDesc`], [`CrossSendDesc`]) or takes such a send. A pattern
    ///   that is only keyed from outside does not count.
    ///
    /// Deactivated tracks play nothing and count for nothing. Such a track is not to be frozen,
    /// and one that is (a saved project) plays live, in every plan. Sidechain keys are not
    /// asked here: a render holds what its key did.
    #[must_use]
    pub fn freeze_breaks_link(&self, track: TrackId) -> bool {
        let Some(desc) = self.tracks.iter().find(|t| t.id == track) else {
            return false;
        };
        let taps = |to: &TrackDesc, from: &TrackDesc| {
            to.aux_output_tap.is_some_and(|tap| {
                tap.source == from.id
                    && from.inserts.first().is_some_and(|insert| {
                        (1..=insert.layout.aux_outputs().len()).contains(&usize::from(tap.bus))
                    })
            })
        };
        self.tracks
            .iter()
            .filter(|other| other.id != track && !other.deactivated)
            .any(|other| {
                taps(other, desc)
                    || taps(desc, other)
                    || desc.sends_midi_to(other)
                    || other.sends_midi_to(desc)
            })
            || self.crosses_from(desc)
    }

    /// A pattern `track` plays gives a cross key or send, or takes a cross send.
    fn crosses_from(&self, track: &TrackDesc) -> bool {
        let plays = |point: MixPoint| match point {
            MixPoint::Track(_) => false,
            MixPoint::PatternChannel(at) => track
                .pattern_clips
                .iter()
                .any(|c| !c.muted && u16::from(c.pattern) == at.pattern),
        };
        // A key from the target's own pattern is in the render.
        let own = |key: &CrossKeyDesc| {
            let MixPoint::PatternChannel(from) = key.source else {
                return false;
            };
            match key.target {
                KeyTarget::Track(_) | KeyTarget::Insert(_) => false,
                KeyTarget::PatternConsole(at) => at.pattern == from.pattern,
                KeyTarget::PatternInsert(id) => self
                    .tracks
                    .iter()
                    .flat_map(|t| t.pattern_chains.iter())
                    .any(|c| c.pattern == from.pattern && c.inserts.iter().any(|i| i.id == id)),
            }
        };
        self.cross_keys.iter().any(|k| plays(k.source) && !own(k))
            || self
                .cross_sends
                .iter()
                .any(|s| s.enabled && (plays(s.source) || plays(s.destination)))
    }

    /// Whether the application lends a processor to this session ([`InsertSource::Instance`], a
    /// lane's [`instance`](LaneInstrumentDesc::instance)): a hosted plug-in, which only the
    /// plug-in main thread may take, prepare and give back. A session that lends none may be
    /// compiled on any one thread ([`SessionCompiler::compile`](crate::plan::SessionCompiler)
    /// makes every processor with its [`ProcessorFactory`], which is `Send + Sync`), and its
    /// plan may be dropped on any thread.
    #[must_use]
    pub fn lends_instances(&self) -> bool {
        self.tracks.iter().any(|track| {
            let chains = track
                .clip_chains
                .iter()
                .chain(track.midi_clip_chains.iter())
                .flat_map(|c| c.inserts.iter())
                .chain(track.pattern_chains.iter().flat_map(|c| c.inserts.iter()));
            track
                .inserts
                .iter()
                .chain(chains)
                .any(|insert| matches!(insert.source, InsertSource::Instance(_)))
                || track.lane_instruments.iter().any(|l| l.instance.is_some())
        })
    }

    /// Ids of the engine-made (factory) inserts and lane instruments of the deactivated tracks:
    /// track inserts, clip and pattern chain inserts. Their running processors are kept with
    /// their state while the track is deactivated.
    pub(crate) fn deactivated_factory_inserts(&self) -> std::collections::BTreeSet<InsertId> {
        let mut ids = std::collections::BTreeSet::new();
        for track in self
            .tracks
            .iter()
            .filter(|t| t.deactivated && t.kind != TrackKind::Master)
        {
            let chains = track
                .clip_chains
                .iter()
                .chain(track.midi_clip_chains.iter())
                .flat_map(|c| c.inserts.iter())
                .chain(track.pattern_chains.iter().flat_map(|c| c.inserts.iter()));
            for insert in track.inserts.iter().chain(chains) {
                if matches!(insert.source, InsertSource::Factory(_)) {
                    ids.insert(insert.id);
                }
            }
            ids.extend(
                track
                    .lane_instruments
                    .iter()
                    .filter(|l| l.instance.is_none())
                    .map(|l| l.id),
            );
        }
        ids
    }

    /// The session as it plays with its frozen and deactivated tracks: every frozen track is
    /// replaced by the track that plays its render ([`TrackDesc::frozen`]), every deactivated
    /// one by its silent stand-in ([`TrackDesc::deactivated`]), and sidechain routes into them
    /// are left out: the inserts they fed do not run, and a freeze render holds what the key
    /// did to them ([`RenderTarget::Freeze`](crate::plan::RenderTarget::Freeze)). A frozen track
    /// whose links to other channels its render cannot hold
    /// ([`freeze_breaks_link`](Self::freeze_breaks_link)) plays live instead.
    pub(crate) fn playing_frozen(&self, tempo: &TempoMap) -> Self {
        let mut played = self.clone();
        let mut frozen = Vec::new();
        for track in &mut played.tracks {
            if let Some(view) = track.played_deactivated() {
                frozen.push(track.id);
                *track = view;
            } else if !self.freeze_breaks_link(track.id)
                && let Some(view) = track.played_frozen(tempo)
            {
                frozen.push(track.id);
                *track = view;
            }
        }
        played
            .routes
            .retain(|r| r.kind != RouteKind::Sidechain || !frozen.contains(&r.destination));
        played.cross_keys.retain(|k| match k.target {
            KeyTarget::Track(id) => !frozen.contains(&id),
            _ => true,
        });
        played
    }
}
