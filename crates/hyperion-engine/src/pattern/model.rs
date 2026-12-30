//! Pattern data: the plain-data description the control side edits ([`PatternSetDesc`]) and the
//! immutable [`PatternSetSnapshot`] the audio thread plays.
//!
//! [`PatternSetSnapshot::build`] does all per-note work the legacy callback repeated every block:
//! swing/nudge, probability, step pitches, roll (note repeat) expansion with velocity shaping and
//! slice overrides, slide-source search, legato links, connection glide windows, vibrato tables
//! and the mixer's topological order. It allocates and must run off the audio thread.

use std::sync::Arc;

use hyperion_midi::scale::TuningTable;

use super::expr::{
    AutoShape, ExprCurve, ExprMode, ExprPoint, ExprTarget, TransitionShape, Vibrato, vibrato_seed,
};
use super::mpe::{MemberNote, effective_channel, member_channels};

/// Number of patterns in a set.
pub const PATTERN_COUNT: usize = 64;
/// Pattern mixer channel slots: 0 = master, then the inserts. A 1.x pattern has 32 inserts;
/// Add Channel grows a pattern up to 63 (the project's `PATTERN_MIXER_MAX_CHANNELS`). 64 is
/// the width of the `u64` send and sidechain masks. Slots a pattern does not have stay at
/// the defaults: no lane plays into them, so the mixer skips them as silent.
pub const MIXER_CHANNELS: usize = 64;
/// The last pattern mixer channel a lane can play into (`MIXER_CHANNELS - 1`).
const LAST_MIXER_CHANNEL: i32 = 63;
const _: () = assert!(MIXER_CHANNELS == 64, "keep LAST_MIXER_CHANNEL in step");
/// Maximum roll / note repeat count.
pub const MAX_REPEAT: i32 = 16;
/// Maximum steps of a pattern.
pub const MAX_STEPS: u32 = 65_536;
/// Steps per beat (fixed, independent of the meter).
pub const STEPS_PER_BEAT: f64 = 4.0;
/// Largest nudge in beats (+-0.49 step).
pub const MAX_NUDGE_BEATS: f64 = 0.49 / STEPS_PER_BEAT;

/// Decoded sample data shared by lane voices (planar, all channels the same length).
#[derive(Debug, Clone, PartialEq)]
pub struct SampleData {
    channels: Box<[Box<[f32]>]>,
    sample_rate: f64,
    frames: usize,
}

impl SampleData {
    /// Sample data from planar channels; channels are cut to the shortest one. A non-positive or
    /// non-finite rate becomes 44.1 kHz (legacy default).
    pub fn new(channels: Vec<Vec<f32>>, sample_rate: f64) -> Self {
        let frames = channels.iter().map(Vec::len).min().unwrap_or(0);
        let channels = channels
            .into_iter()
            .map(|mut c| {
                c.truncate(frames);
                c.into_boxed_slice()
            })
            .collect();
        let sample_rate = if sample_rate.is_finite() && sample_rate > 0.0 {
            sample_rate
        } else {
            44_100.0
        };
        Self {
            channels,
            sample_rate,
            frames,
        }
    }

    /// Source sample rate in Hz.
    pub fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    /// Frames per channel.
    pub fn frames(&self) -> usize {
        self.frames
    }

    /// Number of channels.
    pub fn num_channels(&self) -> usize {
        self.channels.len()
    }

    /// Channel `index` (empty if out of range).
    pub fn channel(&self, index: usize) -> &[f32] {
        self.channels.get(index).map_or(&[], |c| c)
    }
}

/// Sample LFO waveform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LfoShape {
    /// Sine.
    #[default]
    Sine,
    /// Triangle.
    Triangle,
    /// Square.
    Square,
}

/// Sample LFO destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LfoTarget {
    /// Volume multiplier `clamp(1 + mod, 0, 1.5)`.
    #[default]
    Volume,
    /// Balance.
    Pan,
    /// Read speed `2^mod`.
    Pitch,
    /// Filter cutoff.
    Cutoff,
    /// Filter resonance.
    Resonance,
}

/// Per-voice filter type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FilterType {
    /// One-pole low-pass.
    #[default]
    LowPass,
    /// Input minus low-pass.
    HighPass,
}

/// Sampler settings of a sample lane (the legacy `AudioClip` fields the live path reads).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SamplerParams {
    /// Linear gain.
    pub gain: f32,
    /// Pan offset (-1..=1).
    pub pan: f32,
    /// Pitch shift in semitones.
    pub pitch_shift: f32,
    /// Fine tune in cents.
    pub fine_tune: f32,
    /// DAHDS envelope on.
    pub envelope_enabled: bool,
    /// Envelope delay (s).
    pub env_delay: f32,
    /// Envelope attack (s).
    pub env_attack: f32,
    /// Envelope hold (s).
    pub env_hold: f32,
    /// Envelope decay (s).
    pub env_decay: f32,
    /// Envelope sustain level.
    pub env_sustain: f32,
    /// Envelope release (s).
    pub env_release: f32,
    /// LFO on.
    pub lfo_enabled: bool,
    /// LFO waveform.
    pub lfo_shape: LfoShape,
    /// LFO destination.
    pub lfo_target: LfoTarget,
    /// LFO delay (s).
    pub lfo_delay: f32,
    /// LFO fade-in (s).
    pub lfo_attack: f32,
    /// LFO amount (-1..=1).
    pub lfo_amount: f32,
    /// LFO rate (Hz).
    pub lfo_speed: f32,
    /// Filter on.
    pub filter_enabled: bool,
    /// Filter type.
    pub filter_type: FilterType,
    /// Normalised cutoff (0.001..=1, defined at 48 kHz; see `voice` for the rate correction).
    pub filter_cutoff: f32,
    /// Feedback "resonance" (0..=1).
    pub filter_resonance: f32,
    /// Voice limit (1..=32).
    pub max_voices: u32,
    /// Monophonic.
    pub mono: bool,
    /// Mono portamento.
    pub portamento: bool,
    /// Portamento time (s).
    pub portamento_seconds: f32,
    /// Arpeggiator layers on.
    pub arp_enabled: bool,
    /// Arpeggiator octave range (1..=4).
    pub arp_range: i32,
    /// Arpeggiator repeats (1..=8).
    pub arp_repeats: i32,
    /// Arpeggiator step time (s).
    pub arp_time_seconds: f32,
    /// Echo layer count (0..=8).
    pub echo_count: i32,
    /// Echo spacing (s).
    pub echo_time_seconds: f32,
    /// Echo feedback (gain per repeat, 0..=0.95).
    pub echo_feedback: f32,
    /// Echo ping-pong panning.
    pub echo_ping_pong: bool,
    /// Fat (detuned double) layers.
    pub fat_mode: bool,
    /// Fat detune (cents).
    pub fat_detune_cents: f32,
    /// Trim start (normalised).
    pub start_offset: f32,
    /// Trim end (normalised).
    pub end_trim: f32,
    /// Source-start fade (s).
    pub fade_in_seconds: f32,
    /// Source-end fade (s).
    pub fade_out_seconds: f32,
    /// Curve of the source-start fade (2.0 key `sampleFadeInShape`; Linear is the 1.x sound).
    pub fade_in_shape: crate::fade::FadeShape,
    /// Curve of the source-end fade (`sampleFadeOutShape`), mirrored in time.
    pub fade_out_shape: crate::fade::FadeShape,
    /// Sample loop on.
    pub loop_enabled: bool,
    /// Loop start (normalised).
    pub loop_start: f32,
    /// Loop end (normalised).
    pub loop_end: f32,
}

impl Default for SamplerParams {
    fn default() -> Self {
        Self {
            gain: 1.0,
            pan: 0.0,
            pitch_shift: 0.0,
            fine_tune: 0.0,
            envelope_enabled: false,
            env_delay: 0.0,
            env_attack: 0.05,
            env_hold: 0.1,
            env_decay: 0.2,
            env_sustain: 0.8,
            env_release: 0.3,
            lfo_enabled: false,
            lfo_shape: LfoShape::Sine,
            lfo_target: LfoTarget::Volume,
            lfo_delay: 0.0,
            lfo_attack: 0.0,
            lfo_amount: 0.0,
            lfo_speed: 1.0,
            filter_enabled: false,
            filter_type: FilterType::LowPass,
            filter_cutoff: 1.0,
            filter_resonance: 0.0,
            max_voices: 32,
            mono: false,
            portamento: false,
            portamento_seconds: 0.08,
            arp_enabled: false,
            arp_range: 1,
            arp_repeats: 1,
            arp_time_seconds: 0.125,
            echo_count: 0,
            echo_time_seconds: 0.25,
            echo_feedback: 0.35,
            echo_ping_pong: false,
            fat_mode: false,
            fat_detune_cents: 8.0,
            start_offset: 0.0,
            end_trim: 1.0,
            fade_in_seconds: 0.003,
            fade_out_seconds: 0.005,
            fade_in_shape: crate::fade::FadeShape::Linear,
            fade_out_shape: crate::fade::FadeShape::Linear,
            loop_enabled: false,
            loop_start: 0.0,
            loop_end: 1.0,
        }
    }
}

/// What a lane plays.
#[derive(Debug, Clone, Default)]
pub enum LaneSourceDesc {
    /// Nothing (a lane whose sample failed to load: metadata only).
    #[default]
    None,
    /// The internal sampler.
    Sample {
        /// Sample data.
        data: Arc<SampleData>,
        /// Sampler settings.
        params: SamplerParams,
    },
    /// The internal sine instrument (an instrument lane without a sample and without a plug-in).
    Synth,
    /// A plug-in generator fed with MIDI; `generator` is written into [`hyperion_core::Event::port`].
    Plugin {
        /// Generator identity (event port of the generated MIDI).
        generator: u16,
    },
}

/// Two sample sources are equal when they play the same sample data (the same allocation;
/// the audio is not compared) with the same settings.
impl PartialEq for LaneSourceDesc {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::None, Self::None) | (Self::Synth, Self::Synth) => true,
            (
                Self::Sample { data, params },
                Self::Sample {
                    data: other_data,
                    params: other_params,
                },
            ) => Arc::ptr_eq(data, other_data) && params == other_params,
            (
                Self::Plugin { generator },
                Self::Plugin {
                    generator: other_generator,
                },
            ) => generator == other_generator,
            _ => false,
        }
    }
}

/// Origin of a note.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum NoteSource {
    /// Piano-roll note: plays `midi`.
    #[default]
    PianoRoll,
    /// Step-sequencer note: plays `root + step pitch`; rolls follow the step.
    Step {
        /// Step index (`< 0`: derived from the beat for the pitch only).
        index: i32,
    },
}

/// Which notes a lane's view shows. In Song mode a pattern clip
/// plays only those (as in 1.x);
/// Pattern mode and the lane audition play every note.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LaneView {
    /// The step sequencer: step notes only.
    Step,
    /// The piano roll: piano-roll notes only.
    Midi,
    /// Both.
    #[default]
    Hybrid,
}

impl LaneView {
    /// From the project's `viewMode` (0 step, 1 MIDI, 2 hybrid; other numbers match neither
    /// legacy test, so they show every note).
    #[must_use]
    pub fn from_view_mode(view_mode: i32) -> Self {
        match view_mode {
            0 => Self::Step,
            1 => Self::Midi,
            _ => Self::Hybrid,
        }
    }

    /// The view shows a note of `source`.
    #[must_use]
    pub fn shows(self, source: NoteSource) -> bool {
        match self {
            Self::Step => matches!(source, NoteSource::Step { .. }),
            Self::Midi => source == NoteSource::PianoRoll,
            Self::Hybrid => true,
        }
    }
}

/// A note's expression curve.
#[derive(Debug, Clone, PartialEq)]
pub struct ExpressionDesc {
    /// Generation mode.
    pub mode: ExprMode,
    /// Target; lane voices apply only [`ExprTarget::Pitch`].
    pub target: ExprTarget,
    /// Playback enabled.
    pub playback: bool,
    /// AutoShape parameters (and the tension of plain point segments).
    pub auto: AutoShape,
    /// Curve points.
    pub points: Vec<ExprPoint>,
}

impl Default for ExpressionDesc {
    fn default() -> Self {
        Self {
            mode: ExprMode::None,
            target: ExprTarget::Pitch,
            playback: true,
            auto: AutoShape::default(),
            points: Vec::new(),
        }
    }
}

/// A note's vibrato (piano-roll vibrato brush).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct VibratoDesc {
    /// Rate in Hz (0 = off).
    pub rate_hz: f32,
    /// Onset delay in beats.
    pub delay_beats: f64,
    /// Natural drift 0..=1.
    pub drift: f32,
    /// Depth envelope `(normalised time, cents)`.
    pub depth_points: Vec<(f64, f32)>,
}

/// One pattern note.
#[derive(Debug, Clone, PartialEq)]
pub struct NoteDesc {
    /// Stable unique id within the lane.
    pub id: u32,
    /// Start in pattern beats (reduced modulo the pattern length).
    pub beat: f64,
    /// Length in beats (`> 0`).
    pub length: f64,
    /// MIDI note (piano-roll notes).
    pub midi: i32,
    /// Velocity 1..=127.
    pub velocity: f32,
    /// Pan offset.
    pub pan: f32,
    /// Probability 0..=1 (see [`BuildOptions::honour_probability`]).
    pub probability: f32,
    /// Note repeat (roll) count 1..=16.
    pub repeat: i32,
    /// Native slide: glides the preceding note instead of starting a voice.
    pub slide: bool,
    /// Piano roll or step.
    pub source: NoteSource,
    /// Nudge in beats (clamped to +-0.49 step), applied at build time.
    pub nudge_beats: f64,
    /// Expression curve.
    pub expression: ExpressionDesc,
    /// Vibrato.
    pub vibrato: Option<VibratoDesc>,
}

impl Default for NoteDesc {
    fn default() -> Self {
        Self {
            id: 0,
            beat: 0.0,
            length: 0.5,
            midi: 60,
            velocity: 100.0,
            pan: 0.0,
            probability: 1.0,
            repeat: 1,
            slide: false,
            source: NoteSource::PianoRoll,
            nudge_beats: 0.0,
            expression: ExpressionDesc::default(),
            vibrato: None,
        }
    }
}

/// A note-to-note connection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConnectionDesc {
    /// Source note id.
    pub from: u32,
    /// Target note id.
    pub to: u32,
    /// Enabled.
    pub enabled: bool,
    /// Legato: the target continues the source voice (no retrigger).
    pub legato: bool,
    /// Target (lane voices glide only for [`ExprTarget::Pitch`]).
    pub target: ExprTarget,
    /// Transition shape.
    pub shape: TransitionShape,
    /// Glide amount.
    pub amount: f32,
    /// Glide time in beats before the source note's end.
    pub glide_beats: f32,
}

impl Default for ConnectionDesc {
    fn default() -> Self {
        Self {
            from: 0,
            to: 0,
            enabled: true,
            legato: true,
            target: ExprTarget::Pitch,
            shape: TransitionShape::default(),
            amount: 1.0,
            glide_beats: 0.2,
        }
    }
}

/// Per-slice override of a step roll (decoded).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SliceOverride {
    /// Step index.
    pub step: u32,
    /// Slice (repeat) index.
    pub slice: u8,
    /// Pan of the slice (applies to slices > 0).
    pub pan: Option<f32>,
    /// Velocity 1..=127 of the slice.
    pub velocity: Option<f32>,
}

/// One pattern lane.
#[derive(Debug, Clone, PartialEq)]
pub struct LaneDesc {
    /// What the lane plays.
    pub source: LaneSourceDesc,
    /// Muted.
    pub mute: bool,
    /// Pattern mixer channel (clamped to `0..MIXER_CHANNELS`; the project adapter clamps it
    /// to the pattern's channels).
    pub mixer_channel: i32,
    /// MIDI channel 1..=16 of a plug-in lane (0 = 1).
    pub midi_channel: i32,
    /// Lane volume (sample/synth).
    pub volume: f32,
    /// Lane velocity 0..=127 (scales note velocities).
    pub velocity: f32,
    /// Pitch offset in semitones.
    pub pitch: f32,
    /// Pan offset.
    pub pan: f32,
    /// Root note (sample pitch reference, step-note base).
    pub root_note: i32,
    /// Notes.
    pub notes: Vec<NoteDesc>,
    /// Connections.
    pub connections: Vec<ConnectionDesc>,
    /// Per-step roll counts.
    pub step_rolls: Vec<u8>,
    /// Per-step pitch offsets (semitones, rounded).
    pub step_pitches: Vec<f32>,
    /// Roll slice overrides.
    pub slice_overrides: Vec<SliceOverride>,
    /// Choke group, `0` for none. When a lane starts a note, the sounding voices of the
    /// other sample and synth lanes of its group (in the same pattern) fade out fast (the
    /// mono choke's 8 ms): an open hi-hat ends when the closed one plays. A lane does not
    /// choke itself, a muted lane chokes nothing.
    pub choke_group: u8,
    /// Which notes the lane's view shows: Song mode plays only those ([`LaneView`]).
    pub view: LaneView,
    /// The scale the lane plays in; `None` = 12-tone equal. A sample or synth lane tunes its
    /// voices with it. The instrument of a plug-in lane gets its own
    /// ([`InstrumentTuning`](crate::session::InstrumentTuning)); here it only sets how far the
    /// lane's glides and slides between two keys go.
    pub tuning: Option<Arc<TuningTable>>,
}

impl Default for LaneDesc {
    fn default() -> Self {
        Self {
            source: LaneSourceDesc::None,
            mute: false,
            mixer_channel: 0,
            midi_channel: 0,
            volume: 0.8,
            velocity: 100.0,
            pitch: 0.0,
            pan: 0.0,
            root_note: 60,
            notes: Vec::new(),
            connections: Vec::new(),
            step_rolls: Vec::new(),
            step_pitches: Vec::new(),
            slice_overrides: Vec::new(),
            choke_group: 0,
            view: LaneView::Hybrid,
            tuning: None,
        }
    }
}

/// Three-band EQ settings of a mixer channel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EqParams {
    /// Bypass.
    pub bypass: bool,
    /// Low shelf frequency (20..=500 Hz).
    pub low_freq: f32,
    /// Low shelf gain (dB).
    pub low_gain_db: f32,
    /// Low shelf Q (0.3..=2).
    pub low_q: f32,
    /// Peak frequency (500..=5000 Hz).
    pub mid_freq: f32,
    /// Peak gain (dB).
    pub mid_gain_db: f32,
    /// Peak Q (0.3..=8).
    pub mid_q: f32,
    /// High shelf frequency (5000..=20000 Hz).
    pub high_freq: f32,
    /// High shelf gain (dB).
    pub high_gain_db: f32,
    /// High shelf Q (0.3..=2).
    pub high_q: f32,
}

impl Default for EqParams {
    fn default() -> Self {
        Self {
            bypass: false,
            low_freq: 100.0,
            low_gain_db: 0.0,
            low_q: 0.707,
            mid_freq: 1000.0,
            mid_gain_db: 0.0,
            mid_q: 1.0,
            high_freq: 8000.0,
            high_gain_db: 0.0,
            high_q: 0.707,
        }
    }
}

/// One pattern mixer channel.
#[derive(Debug, Clone, PartialEq)]
pub struct MixerChannelDesc {
    /// Enabled.
    pub enabled: bool,
    /// Muted.
    pub mute: bool,
    /// Soloed (inserts only; the master is solo-safe).
    pub solo: bool,
    /// Linear volume.
    pub volume: f32,
    /// Balance.
    pub pan: f32,
    /// Phase invert.
    pub phase_invert: bool,
    /// Swap left/right.
    pub swap_channels: bool,
    /// Manual sends `(destination channel, level)`; default: master at unity.
    pub sends: Vec<(u8, f32)>,
    /// Channels feeding this channel's inserts as sidechain: they are processed before it, so its
    /// keyed slots hear their output of the same block.
    /// Which slot hears which source is the chain's
    /// [`PatternChainDesc::keys`](crate::session::PatternChainDesc::keys).
    pub sidechain_sources: Vec<u8>,
    /// EQ.
    pub eq: EqParams,
}

impl Default for MixerChannelDesc {
    fn default() -> Self {
        Self {
            enabled: true,
            mute: false,
            solo: false,
            volume: 1.0,
            pan: 0.0,
            phase_invert: false,
            swap_channels: false,
            sends: vec![(0, 1.0)],
            sidechain_sources: Vec::new(),
            eq: EqParams::default(),
        }
    }
}

/// Step-note groove applied at build time (as in 1.x): odd 16ths move
/// by `swing16`, off-beat 8ths by `swing8`, the last 16th by `swing16 + swing8 / 2` (beats).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Groove {
    /// Off-beat 8th delay in beats.
    pub swing8: f64,
    /// Odd 16th delay in beats.
    pub swing16: f64,
}

impl Groove {
    fn offset(&self, step: i32) -> f64 {
        match step.rem_euclid(4) {
            1 => self.swing16,
            2 => self.swing8,
            3 => self.swing16 + self.swing8 * 0.5,
            _ => 0.0,
        }
    }
}

/// One pattern.
#[derive(Debug, Clone)]
pub struct PatternDesc {
    /// Length in steps (4 per beat); 0 plays as 16 steps.
    pub length_steps: u32,
    /// Lanes.
    pub lanes: Vec<LaneDesc>,
    /// Mixer channels (index 0 = master); missing channels use the defaults.
    pub mixer: Vec<MixerChannelDesc>,
    /// Groove applied to step notes.
    pub groove: Groove,
}

impl Default for PatternDesc {
    fn default() -> Self {
        Self {
            length_steps: 16,
            lanes: Vec::new(),
            mixer: Vec::new(),
            groove: Groove::default(),
        }
    }
}

/// All patterns of a project (index = pattern number, at most [`PATTERN_COUNT`]).
#[derive(Debug, Clone, Default)]
pub struct PatternSetDesc {
    /// Patterns.
    pub patterns: Vec<PatternDesc>,
}

/// Options of [`PatternSetSnapshot::build`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildOptions {
    /// Apply [`NoteDesc::probability`] (default `true`). The roll is a SplitMix64 hash of the
    /// seed, pattern, lane and note id, decided once per build: export and playback agree and a
    /// note keeps its decision on every loop. `false` reproduces the legacy engine (always plays).
    pub honour_probability: bool,
    /// Seed of the probability roll.
    pub probability_seed: u64,
    /// Version stamp of the snapshot.
    pub version: u64,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            honour_probability: true,
            probability_seed: 0,
            version: 0,
        }
    }
}

/// What [`PatternSetSnapshot::build`] left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BuildStats {
    /// Notes dropped by the probability roll.
    pub probability_dropped: usize,
    /// Notes with a non-finite position or a non-positive length.
    pub invalid_notes: usize,
    /// Patterns beyond [`PATTERN_COUNT`].
    pub patterns_ignored: usize,
}

/// Precomputed trim/loop frames of a sample lane (legacy float arithmetic).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Trim {
    pub(crate) start: i64,
    pub(crate) end: i64,
    pub(crate) loop_start: i64,
    pub(crate) loop_end: i64,
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "legacy float products of normalised positions and frame counts"
)]
impl Trim {
    pub(crate) fn new(total: usize, p: &SamplerParams) -> Self {
        let total_i = i64::try_from(total).unwrap_or(i64::MAX);
        if total_i <= 0 {
            return Self {
                start: 0,
                end: 0,
                loop_start: 0,
                loop_end: 0,
            };
        }
        let tf = total as f32;
        let start = (((p.start_offset.clamp(0.0, 1.0)) * tf).floor() as i64).clamp(0, total_i - 1);
        let end = ((p.end_trim.clamp(0.0, 1.0) * tf).ceil() as i64).clamp(start + 1, total_i);
        let loop_start = ((p.loop_start.clamp(0.0, 1.0) * tf).floor() as i64).clamp(start, end - 1);
        let loop_end = ((p.loop_end.clamp(0.0, 1.0) * tf).ceil() as i64).clamp(loop_start + 1, end);
        Self {
            start,
            end,
            loop_start,
            loop_end,
        }
    }
}

/// A sample lane's source.
#[derive(Debug, Clone)]
pub(crate) struct SampleLane {
    pub(crate) data: Arc<SampleData>,
    pub(crate) params: SamplerParams,
    pub(crate) trim: Trim,
}

/// What a lane plays (snapshot form).
#[derive(Debug, Clone)]
pub(crate) enum LaneSource {
    Silent,
    Sample(Arc<SampleLane>),
    Synth,
    Plugin { generator: u16 },
}

/// One occurrence of a note (a roll slice or the note itself), pattern-local.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NoteEvent {
    /// Parent note id.
    pub note_id: u32,
    /// Roll slice index.
    pub repeat: u8,
    /// Onset in pattern beats, in `0..pattern_beats`.
    pub beat: f64,
    /// Length in beats.
    pub length: f64,
    /// MIDI note played (step pitch resolved).
    pub midi: u8,
    /// Velocity 1..=127 after roll shaping and slice overrides.
    pub velocity: f32,
    /// Pan offset.
    pub pan: f32,
    /// Native slide (no voice of its own).
    pub slide: bool,
    /// Note id of the slide source.
    pub slide_source: Option<u32>,
    /// Source note id of an incoming legato connection.
    pub legato_in: Option<u32>,
    /// The note has an outgoing legato connection (no release, no note-off).
    pub legato_out: bool,
    /// Index of the parent in the lane's note table.
    pub(crate) note: u32,
    /// Played MIDI note of the slide source.
    pub(crate) slide_source_midi: u8,
    /// Some slide glides from this note (its MIDI note-off resets the pitch wheel).
    pub(crate) feeds_slide: bool,
}

/// A connection glide window on the source note (pattern beats).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct GlideWindow {
    pub(crate) start: f64,
    pub(crate) end: f64,
    pub(crate) shape: TransitionShape,
    pub(crate) semitones: f32,
    pub(crate) amount: f32,
    /// What the glide moves (lane voices only build pitch glides).
    pub(crate) target: ExprTarget,
}

/// A pitch link's glide into its target note on a lane voice: the
/// voice starts `semitones` away from its own pitch (the source pitch, scaled by the link's
/// amount) and reaches it after `beats`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct GlideIn {
    pub(crate) semitones: f32,
    pub(crate) beats: f64,
    pub(crate) shape: TransitionShape,
}

/// Per-note data the voices look up by id.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NoteInfo {
    pub(crate) id: u32,
    pub(crate) length: f64,
    pub(crate) curve: Option<ExprCurve>,
    pub(crate) vibrato: Option<Vibrato>,
    pub(crate) glides: Box<[GlideWindow]>,
    /// An incoming non-legato pitch link glides the voice in (sample and synth lanes).
    pub(crate) glide_in: Option<GlideIn>,
    /// Target of `curve` (always pitch on sample and synth lanes).
    pub(crate) target: ExprTarget,
    /// Member channel `2..=16` of an expressive note on a plug-in lane (`0`: none).
    pub(crate) mpe_channel: u8,
    /// Start of the note in pattern beats before wrapping (the glide windows count from it).
    pub(crate) beat: f64,
    /// Beats from the note start after which its vibrato stops (an outgoing legato glide
    /// takes the pitch over).
    pub(crate) vibrato_end: f64,
}

/// One lane of a [`PatternSnapshot`].
#[derive(Debug, Clone)]
pub struct LaneSnapshot {
    pub(crate) source: LaneSource,
    pub(crate) mute: bool,
    pub(crate) mixer_channel: usize,
    pub(crate) midi_channel: u8,
    pub(crate) volume: f32,
    pub(crate) velocity: f32,
    pub(crate) pitch: f32,
    pub(crate) pan: f32,
    pub(crate) root_note: i32,
    // Shared, like the sample lane and a pattern's mixer: a snapshot built for an edit holds
    // the data of the lanes the edit did not touch, not a copy.
    pub(crate) events: Arc<[NoteEvent]>,
    /// The occurrences Song mode plays, when the lane's view hides some ([`LaneView`]).
    pub(crate) song_events: Option<Arc<[NoteEvent]>>,
    /// Sorted by id.
    pub(crate) notes: Arc<[NoteInfo]>,
    pub(crate) has_glides: bool,
    /// Some note has a member channel (plug-in lanes).
    pub(crate) has_mpe: bool,
    /// Choke group (`0`: none).
    pub(crate) choke_group: u8,
    /// The lane's scale ([`LaneDesc::tuning`]).
    pub(crate) tuning: Option<Arc<TuningTable>>,
}

/// How far the scale `tuning` moves `key` from its 12-tone equal pitch, in semitones; exactly
/// 0 without a scale.
pub(crate) fn key_shift(tuning: Option<&TuningTable>, key: i32) -> f32 {
    tuning.map_or(0.0, |table| {
        table.cents(u8::try_from(key.clamp(0, 127)).unwrap_or(0)) / 100.0
    })
}

impl LaneSnapshot {
    /// [`key_shift`] of this lane.
    pub(crate) fn key_shift(&self, key: i32) -> f32 {
        key_shift(self.tuning.as_deref(), key)
    }

    /// Whether the lane's scale gives `key` a note (always without a scale).
    pub(crate) fn sounds(&self, key: i32) -> bool {
        self.tuning
            .as_ref()
            .is_none_or(|table| u8::try_from(key).is_ok_and(|key| table.sounds(key)))
    }

    /// The lane's choke group ([`LaneDesc::choke_group`]), `0` for none.
    pub fn choke_group(&self) -> u8 {
        self.choke_group
    }

    /// Occurrences sorted by onset beat (then note order, then roll slice).
    pub fn events(&self) -> &[NoteEvent] {
        &self.events
    }

    /// The occurrences Song mode plays: those of the notes the lane's view shows
    /// ([`LaneView`]), in the order of [`Self::events`].
    pub fn song_events(&self) -> &[NoteEvent] {
        self.song_events.as_deref().unwrap_or(&self.events)
    }

    /// [`Self::song_events`] for Song mode, else [`Self::events`].
    pub(crate) fn events_for(&self, song: bool) -> &[NoteEvent] {
        if song {
            self.song_events()
        } else {
            &self.events
        }
    }

    /// `true` for a muted lane.
    pub fn is_muted(&self) -> bool {
        self.mute
    }

    /// Target mixer insert.
    pub fn mixer_channel(&self) -> usize {
        self.mixer_channel
    }

    pub(crate) fn note(&self, id: u32) -> Option<&NoteInfo> {
        let i = self.notes.partition_point(|n| n.id < id);
        self.notes.get(i).filter(|n| n.id == id)
    }

    pub(crate) fn note_at(&self, index: u32) -> Option<&NoteInfo> {
        self.notes.get(usize::try_from(index).ok()?)
    }

    /// Identity of the lane's sample (`0` when it has none): voices of a replaced sample are cut.
    pub(crate) fn sample_key(&self) -> usize {
        match &self.source {
            LaneSource::Sample(s) => Arc::as_ptr(&s.data) as usize,
            _ => 0,
        }
    }

    pub(crate) fn kind_code(&self) -> u8 {
        match self.source {
            LaneSource::Silent => 0,
            LaneSource::Sample(_) => 1,
            LaneSource::Synth => 2,
            LaneSource::Plugin { .. } => 3,
        }
    }
}

/// Mixer channel parameters (snapshot form).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ChannelParams {
    pub(crate) enabled: bool,
    pub(crate) mute: bool,
    pub(crate) solo: bool,
    pub(crate) volume: f32,
    pub(crate) pan: f32,
    pub(crate) phase_invert: bool,
    pub(crate) swap: bool,
    /// Send levels; a send exists iff its bit is set in `send_mask`.
    pub(crate) sends: [f32; MIXER_CHANNELS],
    pub(crate) send_mask: u64,
    pub(crate) eq: EqParams,
}

impl Default for ChannelParams {
    fn default() -> Self {
        let mut sends = [0.0; MIXER_CHANNELS];
        sends[0] = 1.0;
        Self {
            enabled: true,
            mute: false,
            solo: false,
            volume: 1.0,
            pan: 0.0,
            phase_invert: false,
            swap: false,
            sends,
            send_mask: 1,
            eq: EqParams::default(),
        }
    }
}

impl ChannelParams {
    pub(crate) fn sends_to(&self, d: usize) -> bool {
        d < MIXER_CHANNELS && self.send_mask & (1u64 << d) != 0
    }
}

/// A pattern's mixer: channel parameters and the processing order.
#[derive(Debug, Clone, PartialEq)]
pub struct MixerSnapshot {
    pub(crate) channels: [ChannelParams; MIXER_CHANNELS],
    /// Inserts `1..MIXER_CHANNELS` in DFS post-order (sources before the channels they feed).
    pub(crate) order: [u8; MIXER_CHANNELS - 1],
    pub(crate) cyclic: bool,
    pub(crate) any_solo: bool,
}

impl MixerSnapshot {
    /// Processing order of the inserts (sources first, legacy DFS post-order).
    pub fn order(&self) -> &[u8] {
        &self.order
    }

    /// `true` when sends or sidechains form a cycle.
    pub fn is_cyclic(&self) -> bool {
        self.cyclic
    }

    pub(crate) fn is_active(&self, c: usize) -> bool {
        self.channels
            .get(c)
            .is_some_and(|p| p.enabled && !p.mute && (!self.any_solo || p.solo))
    }

    #[expect(
        clippy::large_stack_arrays,
        reason = "64 channels; built off the audio thread when a pattern is compiled"
    )]
    pub(crate) fn build(descs: &[MixerChannelDesc]) -> Self {
        let mut channels = [ChannelParams::default(); MIXER_CHANNELS];
        let mut sidechains = [0u64; MIXER_CHANNELS];
        for (c, d) in descs.iter().take(MIXER_CHANNELS).enumerate() {
            let mut p = ChannelParams {
                enabled: d.enabled,
                mute: d.mute,
                solo: d.solo,
                volume: if d.volume.is_finite() { d.volume } else { 0.0 },
                pan: if d.pan.is_finite() { d.pan } else { 0.0 },
                phase_invert: d.phase_invert,
                swap: d.swap_channels,
                sends: [0.0; MIXER_CHANNELS],
                send_mask: 0,
                eq: d.eq,
            };
            for &(dest, level) in &d.sends {
                let dest = usize::from(dest);
                if dest < MIXER_CHANNELS && dest != c {
                    p.sends[dest] = if level.is_finite() { level } else { 0.0 };
                    p.send_mask |= 1u64 << dest;
                }
            }
            for &s in &d.sidechain_sources {
                if (1..MIXER_CHANNELS).contains(&usize::from(s)) {
                    sidechains[c] |= 1u64 << s;
                }
            }
            channels[c] = p;
        }
        let any_solo = channels.iter().skip(1).any(|p| p.solo);

        // Legacy DFS (MVP 6149-6205): edge v -> u when v sends to u or feeds u's sidechain.
        struct Dfs<'a> {
            channels: &'a [ChannelParams; MIXER_CHANNELS],
            sidechains: &'a [u64; MIXER_CHANNELS],
            visited: [bool; MIXER_CHANNELS],
            marked: [bool; MIXER_CHANNELS],
            order: Vec<u8>,
            cyclic: bool,
        }
        impl Dfs<'_> {
            fn feeds(&self, v: usize, u: usize) -> bool {
                self.channels[v].sends_to(u) || self.sidechains[u] & (1u64 << v) != 0
            }
            fn visit(&mut self, u: usize) {
                if self.marked[u] {
                    self.cyclic = true;
                    return;
                }
                if self.visited[u] {
                    return;
                }
                self.marked[u] = true;
                for v in 1..MIXER_CHANNELS {
                    if v != u && self.feeds(v, u) {
                        self.visit(v);
                    }
                }
                self.marked[u] = false;
                self.visited[u] = true;
                self.order.push(u8::try_from(u).unwrap_or(0));
            }
        }
        let mut dfs = Dfs {
            channels: &channels,
            sidechains: &sidechains,
            visited: [false; MIXER_CHANNELS],
            marked: [false; MIXER_CHANNELS],
            order: Vec::with_capacity(MIXER_CHANNELS),
            cyclic: false,
        };
        for u in 1..MIXER_CHANNELS {
            dfs.visit(u);
        }
        let mut order = [0u8; MIXER_CHANNELS - 1];
        for (slot, c) in order.iter_mut().zip(&dfs.order) {
            *slot = *c;
        }
        let cyclic = dfs.cyclic;
        Self {
            channels,
            order,
            cyclic,
            any_solo,
        }
    }
}

/// One pattern of a [`PatternSetSnapshot`].
#[derive(Debug, Clone)]
pub struct PatternSnapshot {
    pub(crate) pattern_beats: f64,
    pub(crate) lanes: Box<[LaneSnapshot]>,
    pub(crate) mixer: Arc<MixerSnapshot>,
}

impl PatternSnapshot {
    fn empty() -> Self {
        Self {
            pattern_beats: 4.0,
            lanes: Box::new([]),
            mixer: Arc::new(MixerSnapshot::build(&[])),
        }
    }

    /// Pattern length in beats.
    pub fn pattern_beats(&self) -> f64 {
        self.pattern_beats
    }

    /// Lanes.
    pub fn lanes(&self) -> &[LaneSnapshot] {
        &self.lanes
    }

    /// Mixer.
    pub fn mixer(&self) -> &MixerSnapshot {
        &self.mixer
    }
}

/// Immutable pattern set the audio thread plays: always [`PATTERN_COUNT`] patterns.
///
/// Built off the audio thread; hand it over by pointer and retire the old one off the audio
/// thread (the sample data inside is shared through [`Arc`]).
#[derive(Debug, Clone)]
pub struct PatternSetSnapshot {
    patterns: Box<[Arc<PatternSnapshot>]>,
    version: u64,
}

impl Default for PatternSetSnapshot {
    fn default() -> Self {
        Self::empty()
    }
}

/// SplitMix64 finaliser.
const fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[allow(
    clippy::cast_precision_loss,
    reason = "a 53-bit integer converts to f64 exactly"
)]
fn probability_keeps(seed: u64, pattern: usize, lane: usize, note: &NoteDesc) -> bool {
    let p = note.probability;
    if p.is_nan() || p >= 1.0 {
        return true;
    }
    if p <= 0.0 {
        return false;
    }
    let h = mix(mix(mix(mix(seed) ^ pattern as u64) ^ lane as u64) ^ u64::from(note.id));
    let unit = (h >> 11) as f64 * (1.0 / (1u64 << 53) as f64);
    unit < f64::from(p)
}

/// The key a note plays: a step note takes the lane's root plus its step pitch, a piano roll note
/// its own key.
#[allow(
    clippy::cast_possible_truncation,
    reason = "step indices and pitches are small; values are clamped"
)]
fn playback_midi(lane: &LaneDesc, note: &NoteDesc) -> u8 {
    let midi = match note.source {
        NoteSource::Step { index } => {
            let step = if index < 0 {
                (note.beat / 0.25).round_ties_even() as i64
            } else {
                i64::from(index)
            };
            let pitch = usize::try_from(step)
                .ok()
                .and_then(|s| lane.step_pitches.get(s))
                .copied()
                .filter(|p| p.is_finite())
                .unwrap_or(0.0);
            i64::from(lane.root_note) + pitch.round_ties_even() as i64
        }
        NoteSource::PianoRoll => i64::from(note.midi),
    };
    u8::try_from(midi.clamp(0, 127)).unwrap_or(0)
}

fn step_index(note: &NoteDesc) -> Option<usize> {
    match note.source {
        NoteSource::Step { index }
            if index >= 0 && index < i32::try_from(MAX_STEPS).unwrap_or(i32::MAX) =>
        {
            usize::try_from(index).ok()
        }
        _ => None,
    }
}

fn step_roll(lane: &LaneDesc, step: usize) -> i32 {
    i32::from(lane.step_rolls.get(step).copied().unwrap_or(1)).clamp(1, MAX_REPEAT)
}

fn slice_override(lane: &LaneDesc, step: usize, slice: i32) -> Option<&SliceOverride> {
    lane.slice_overrides
        .iter()
        .find(|o| usize::try_from(o.step).ok() == Some(step) && i32::from(o.slice) == slice)
}

impl PatternSetSnapshot {
    /// A set of 64 empty patterns.
    pub fn empty() -> Self {
        let empty = Arc::new(PatternSnapshot::empty());
        Self {
            patterns: vec![empty; PATTERN_COUNT].into_boxed_slice(),
            version: 0,
        }
    }

    /// Version stamp ([`BuildOptions::version`]).
    pub fn version(&self) -> u64 {
        self.version
    }

    /// The generator of lane `lane` of pattern `pattern` when it is a plug-in lane.
    pub(crate) fn lane_generator(&self, pattern: u8, lane: u32) -> Option<u16> {
        let lane = self
            .pattern(usize::from(pattern))?
            .lanes()
            .get(usize::try_from(lane).ok()?)?;
        match lane.source {
            LaneSource::Plugin { generator } => Some(generator),
            _ => None,
        }
    }

    /// Pattern `index` (`None` beyond [`PATTERN_COUNT`]).
    pub fn pattern(&self, index: usize) -> Option<&PatternSnapshot> {
        self.patterns.get(index).map(Arc::as_ref)
    }

    /// Compiles `desc` (allocates; call off the audio thread).
    pub fn build(desc: &PatternSetDesc, options: &BuildOptions) -> (Self, BuildStats) {
        let mut stats = BuildStats {
            patterns_ignored: desc.patterns.len().saturating_sub(PATTERN_COUNT),
            ..BuildStats::default()
        };
        let mut patterns: Vec<Arc<PatternSnapshot>> = Vec::with_capacity(PATTERN_COUNT);
        for (p, pd) in desc.patterns.iter().take(PATTERN_COUNT).enumerate() {
            patterns.push(Arc::new(build_pattern(p, pd, options, &mut stats)));
        }
        if patterns.len() < PATTERN_COUNT {
            let empty = Arc::new(PatternSnapshot::empty());
            patterns.resize(PATTERN_COUNT, empty);
        }
        (
            Self {
                patterns: patterns.into_boxed_slice(),
                version: options.version,
            },
            stats,
        )
    }

    /// [`build`](Self::build) for an edit: `previous` is the snapshot that was built from
    /// `previous_desc` with the same `options`. Every lane whose description is the same as
    /// before (in a pattern of the same length and groove) is taken over from `previous`
    /// instead of being built again, and so is a pattern's mixer; only what the edit touched
    /// is computed. The result is the snapshot [`build`](Self::build) gives for `desc`.
    ///
    /// What is taken over is shared with `previous`, not copied: a pattern the edit left
    /// alone is the same allocation in both snapshots, and so are the notes of an unchanged
    /// lane of a pattern that did change.
    ///
    /// The statistics count the lanes that were built, not the ones taken over.
    pub fn rebuild(
        previous: &Self,
        previous_desc: &PatternSetDesc,
        desc: &PatternSetDesc,
        options: &BuildOptions,
    ) -> (Self, BuildStats) {
        let mut stats = BuildStats {
            patterns_ignored: desc.patterns.len().saturating_sub(PATTERN_COUNT),
            ..BuildStats::default()
        };
        let mut patterns: Vec<Arc<PatternSnapshot>> = Vec::with_capacity(PATTERN_COUNT);
        let mut empty: Option<Arc<PatternSnapshot>> = None;
        for p in 0..PATTERN_COUNT {
            let pattern = match (
                desc.patterns.get(p),
                previous_desc.patterns.get(p),
                previous.patterns.get(p),
            ) {
                (Some(pd), Some(old_desc), Some(old)) => {
                    rebuild_pattern(p, pd, old_desc, old, options, &mut stats)
                }
                (Some(pd), _, _) => Arc::new(build_pattern(p, pd, options, &mut stats)),
                // No pattern here, before and now: the empty one is taken over.
                (None, None, Some(old)) => Arc::clone(old),
                (None, _, _) => {
                    Arc::clone(empty.get_or_insert_with(|| Arc::new(PatternSnapshot::empty())))
                }
            };
            patterns.push(pattern);
        }
        (
            Self {
                patterns: patterns.into_boxed_slice(),
                version: options.version,
            },
            stats,
        )
    }
}

/// [`build_pattern`] that takes over the lanes and the mixer `old_snapshot` (built from
/// `old`) already holds.
#[allow(
    clippy::cast_precision_loss,
    reason = "pattern step counts are at most 65536"
)]
fn rebuild_pattern(
    index: usize,
    pd: &PatternDesc,
    old: &PatternDesc,
    old_snapshot: &Arc<PatternSnapshot>,
    options: &BuildOptions,
    stats: &mut BuildStats,
) -> Arc<PatternSnapshot> {
    // A lane is built from its description, the pattern's length and its groove.
    if pd.length_steps != old.length_steps || pd.groove != old.groove {
        return Arc::new(build_pattern(index, pd, options, stats));
    }
    let same_mixer = pd.mixer == old.mixer;
    if same_mixer && pd.lanes == old.lanes {
        // Nothing of this pattern changed: it is the old one.
        return Arc::clone(old_snapshot);
    }
    let steps = pd.length_steps.min(MAX_STEPS);
    let pattern_beats = if steps == 0 {
        4.0
    } else {
        f64::from(steps) / STEPS_PER_BEAT
    };
    let lanes = pd
        .lanes
        .iter()
        .enumerate()
        .map(
            |(l, lane)| match (old.lanes.get(l), old_snapshot.lanes.get(l)) {
                (Some(old_lane), Some(built)) if old_lane == lane => built.clone(),
                _ => build_lane(index, l, lane, pattern_beats, pd.groove, options, stats),
            },
        )
        .collect();
    let mixer = if same_mixer {
        Arc::clone(&old_snapshot.mixer)
    } else {
        Arc::new(MixerSnapshot::build(&pd.mixer))
    };
    Arc::new(PatternSnapshot {
        pattern_beats,
        lanes,
        mixer,
    })
}

#[allow(
    clippy::cast_precision_loss,
    reason = "pattern step counts are at most 65536"
)]
fn build_pattern(
    index: usize,
    pd: &PatternDesc,
    options: &BuildOptions,
    stats: &mut BuildStats,
) -> PatternSnapshot {
    let steps = pd.length_steps.min(MAX_STEPS);
    let pattern_beats = if steps == 0 {
        4.0
    } else {
        f64::from(steps) / STEPS_PER_BEAT
    };
    let lanes = pd
        .lanes
        .iter()
        .enumerate()
        .map(|(l, lane)| build_lane(index, l, lane, pattern_beats, pd.groove, options, stats))
        .collect();
    PatternSnapshot {
        pattern_beats,
        lanes,
        mixer: Arc::new(MixerSnapshot::build(&pd.mixer)),
    }
}

/// A note after filtering, groove and nudge.
struct Prepared<'a> {
    desc: &'a NoteDesc,
    beat: f64,
    order: usize,
}

#[allow(
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    reason = "one pass over the lane's notes; small counts"
)]
fn build_lane(
    pattern: usize,
    lane_index: usize,
    lane: &LaneDesc,
    pattern_beats: f64,
    groove: Groove,
    options: &BuildOptions,
    stats: &mut BuildStats,
) -> LaneSnapshot {
    let source = match &lane.source {
        LaneSourceDesc::None => LaneSource::Silent,
        LaneSourceDesc::Sample { data, params } => {
            if data.frames() == 0 || data.num_channels() == 0 {
                LaneSource::Silent
            } else {
                LaneSource::Sample(Arc::new(SampleLane {
                    data: Arc::clone(data),
                    params: *params,
                    trim: Trim::new(data.frames(), params),
                }))
            }
        }
        LaneSourceDesc::Synth => LaneSource::Synth,
        LaneSourceDesc::Plugin { generator } => LaneSource::Plugin {
            generator: *generator,
        },
    };

    // 1. Filter, groove, nudge.
    let mut notes: Vec<Prepared<'_>> = Vec::with_capacity(lane.notes.len());
    for (order, n) in lane.notes.iter().enumerate() {
        if !(n.beat.is_finite() && n.length.is_finite() && n.length > 0.0) {
            stats.invalid_notes += 1;
            continue;
        }
        if options.honour_probability
            && !probability_keeps(options.probability_seed, pattern, lane_index, n)
        {
            stats.probability_dropped += 1;
            continue;
        }
        let mut beat = n.beat;
        if let NoteSource::Step { index } = n.source {
            beat += groove.offset(index);
        }
        if n.nudge_beats.is_finite() {
            beat += n.nudge_beats.clamp(-MAX_NUDGE_BEATS, MAX_NUDGE_BEATS);
        }
        notes.push(Prepared {
            desc: n,
            beat,
            order,
        });
    }

    // 2. Exact step occurrences.
    let explicit = |n: &NoteDesc| -> bool {
        let Some(step) = step_index(n) else {
            return false;
        };
        let mut count = 0;
        let mut repeats = false;
        for other in &notes {
            if step_index(other.desc) == Some(step) {
                count += 1;
                repeats |= other.desc.repeat > 1;
            }
        }
        count > 1 && count == step_roll(lane, step) && !repeats
    };

    let alive = |id: u32| notes.iter().any(|n| n.desc.id == id);
    let connections: Vec<&ConnectionDesc> = lane
        .connections
        .iter()
        .filter(|c| c.enabled && c.legato && alive(c.from) && alive(c.to))
        .collect();
    // A plug-in lane sends every enabled connection as MIDI on the source note's member
    // channel, whatever its target; lane voices glide only along legato pitch connections.
    let plugin = matches!(source, LaneSource::Plugin { .. });
    let links: Vec<&ConnectionDesc> = lane
        .connections
        .iter()
        .filter(|c| c.enabled && c.from != c.to && alive(c.from) && alive(c.to))
        .collect();

    // 3. Note table (sorted by id) with curves, vibrato and glides.
    let mut infos: Vec<NoteInfo> = Vec::with_capacity(notes.len());
    let mut expressive: Vec<bool> = Vec::with_capacity(notes.len());
    for n in &notes {
        let d = n.desc;
        let e = &d.expression;
        let curve = (e.playback && (plugin || e.target == ExprTarget::Pitch)).then(|| {
            let mut points: Vec<ExprPoint> = e
                .points
                .iter()
                .copied()
                .filter(|p| p.time.is_finite() && p.value.is_finite())
                .collect();
            points.sort_by(|a, b| a.time.total_cmp(&b.time));
            ExprCurve {
                mode: e.mode,
                auto: e.auto,
                points: points.into_boxed_slice(),
            }
        });
        let curve = curve.filter(ExprCurve::is_active);
        let vibrato = d.vibrato.as_ref().and_then(|v| {
            (v.rate_hz > 0.0 && !v.depth_points.is_empty()).then(|| Vibrato {
                rate_hz: v.rate_hz,
                delay_beats: v.delay_beats,
                drift: v.drift,
                seed: vibrato_seed(d.midi, n.beat),
                cents: Vibrato::table_from_points(&v.depth_points),
            })
        });
        let mut glides = Vec::new();
        let glide_links = if plugin { &links } else { &connections };
        for c in glide_links
            .iter()
            .filter(|c| c.from == d.id && (plugin || c.target == ExprTarget::Pitch))
        {
            let Some(to) = notes.iter().find(|m| m.desc.id == c.to) else {
                continue;
            };
            let from_end = n.beat + d.length;
            let glide = f64::from(c.glide_beats);
            let (start, end) = if to.desc.slide {
                (to.beat, to.beat + to.desc.length.max(0.01))
            } else {
                (
                    (from_end - glide).clamp(n.beat, from_end.max(n.beat)),
                    to.beat,
                )
            };
            let semitones = tuned_key(lane, to.desc) - tuned_key(lane, d);
            glides.push(GlideWindow {
                start,
                end,
                shape: c.shape,
                semitones,
                amount: c.amount,
                target: c.target,
            });
        }
        let vibrato_end = connections
            .iter()
            .filter(|c| c.from == d.id)
            .map(|c| (d.length - f64::from(c.glide_beats.max(0.0))).max(0.0))
            .fold(d.length, f64::min);
        expressive.push((curve.is_some() && e.mode != ExprMode::None) || vibrato.is_some());
        // An enabled non-legato pitch link glides its target note in from the source pitch (a
        // legato link continues the source voice through its
        // glide window above instead). A mono portamento lane already glides.
        let portamento =
            matches!(&source, LaneSource::Sample(s) if s.params.mono && s.params.portamento);
        let glide_in = if plugin || portamento {
            None
        } else {
            links
                .iter()
                .filter(|c| c.to == d.id && !c.legato && c.target == ExprTarget::Pitch)
                .find_map(|c| {
                    let from = notes.iter().find(|m| m.desc.id == c.from)?;
                    let semitones = (tuned_key(lane, from.desc) - tuned_key(lane, d))
                        * c.amount.clamp(0.0, 1.0);
                    let length = d.length.max(0.01);
                    let beats = if d.slide {
                        length
                    } else {
                        f64::from(c.glide_beats).clamp(0.01, length)
                    };
                    (semitones.abs() > 1.0e-3).then_some(GlideIn {
                        semitones,
                        beats,
                        shape: c.shape,
                    })
                })
        };
        infos.push(NoteInfo {
            id: d.id,
            length: d.length,
            curve,
            vibrato,
            glides: glides.into_boxed_slice(),
            glide_in,
            target: e.target,
            mpe_channel: 0,
            beat: n.beat,
            vibrato_end,
        });
    }
    if plugin {
        // Member channels in playing order.
        let mut order: Vec<usize> = (0..notes.len()).collect();
        order.sort_by(|&a, &b| {
            notes[a]
                .beat
                .total_cmp(&notes[b].beat)
                .then(notes[a].order.cmp(&notes[b].order))
        });
        let rank_of = |id: u32| order.iter().position(|&i| notes[i].desc.id == id);
        let member_notes: Vec<MemberNote> = order
            .iter()
            .map(|&i| MemberNote {
                beat: notes[i].beat,
                length: notes[i].desc.length,
                expressive: expressive[i],
            })
            .collect();
        let member_links: Vec<(usize, usize, bool)> = links
            .iter()
            .filter_map(|c| Some((rank_of(c.from)?, rank_of(c.to)?, c.legato)))
            .collect();
        let channels = member_channels(
            &member_notes,
            &member_links,
            effective_channel(lane.midi_channel),
        );
        for (&i, &channel) in order.iter().zip(&channels) {
            infos[i].mpe_channel = channel;
        }
    }
    let has_mpe = infos.iter().any(|i| i.mpe_channel > 0);
    // Stable sort by id: on duplicate ids the first note wins the lookup.
    let mut by_id: Vec<usize> = (0..infos.len()).collect();
    by_id.sort_by_key(|&i| infos[i].id);
    let mut position_of = vec![0u32; infos.len()];
    for (pos, &i) in by_id.iter().enumerate() {
        position_of[i] = u32::try_from(pos).unwrap_or(u32::MAX);
    }
    let has_glides = infos
        .iter()
        .any(|i| !i.glides.is_empty() || i.glide_in.is_some());

    // 4. Occurrences.
    let mut events: Vec<(usize, NoteEvent, bool)> = Vec::new();
    for (k_note, n) in notes.iter().enumerate() {
        let d = n.desc;
        let shown = lane.view.shows(d.source);
        let step = step_index(d);
        let repeat = if explicit(d) {
            1
        } else {
            let r = d.repeat.clamp(1, MAX_REPEAT);
            step.map_or(r, |s| r.max(step_roll(lane, s)))
        };
        let slide_source = if d.slide {
            notes
                .iter()
                .filter(|c| {
                    !c.desc.slide
                        && c.desc.id != d.id
                        && c.beat < n.beat
                        && c.beat + c.desc.length + 1.0e-6 >= n.beat
                })
                .max_by(|a, b| a.beat.total_cmp(&b.beat))
                .map(|c| c.desc.id)
        } else {
            None
        };
        let slide_source_midi = slide_source
            .and_then(|id| notes.iter().find(|m| m.desc.id == id))
            .map_or(0, |m| playback_midi(lane, m.desc));
        let legato_in = connections.iter().find(|c| c.to == d.id).map(|c| c.from);
        let legato_out = connections.iter().any(|c| c.from == d.id);
        let midi = playback_midi(lane, d);
        let velocity = if d.velocity.is_finite() {
            d.velocity
        } else {
            100.0
        };
        let pan = if d.pan.is_finite() { d.pan } else { 0.0 };
        for k in 0..repeat {
            let (beat, length, mut vel, mut pan) = if repeat > 1 {
                let span = if step.is_some() {
                    0.25
                } else {
                    d.length.max(0.031_25)
                };
                let slice = (span / f64::from(repeat)).max(0.01);
                let shape = if repeat == 2 {
                    if k == 0 { 1.0 } else { 0.82 }
                } else {
                    0.72 + 0.28 * (k + 1) as f32 / repeat as f32
                };
                (
                    n.beat + slice * f64::from(k),
                    (slice * 0.86).max(0.01),
                    (velocity * shape).clamp(1.0, 127.0),
                    pan,
                )
            } else {
                (n.beat, d.length, velocity, pan)
            };
            if repeat > 1
                && let Some(s) = step
                && let Some(o) = slice_override(lane, s, k)
            {
                if k > 0
                    && let Some(p) = o.pan.filter(|p| p.is_finite())
                {
                    pan = p;
                }
                if let Some(v) = o.velocity.filter(|v| v.is_finite()) {
                    vel = v;
                }
            }
            events.push((
                n.order,
                NoteEvent {
                    note_id: d.id,
                    repeat: u8::try_from(k).unwrap_or(0),
                    beat: beat.rem_euclid(pattern_beats),
                    length,
                    midi,
                    velocity: vel,
                    pan,
                    slide: d.slide,
                    slide_source,
                    legato_in,
                    legato_out,
                    note: position_of[k_note],
                    slide_source_midi,
                    feeds_slide: false,
                },
                shown,
            ));
        }
    }
    events.sort_by(|(oa, a, _), (ob, b, _)| {
        a.beat
            .total_cmp(&b.beat)
            .then(oa.cmp(ob))
            .then(a.repeat.cmp(&b.repeat))
    });
    let slide_sources: Vec<u32> = events
        .iter()
        .filter_map(|(_, e, _)| e.slide_source)
        .collect();
    for (_, e, _) in &mut events {
        e.feeds_slide = !e.slide && slide_sources.contains(&e.note_id);
    }
    let mut sorted_infos: Vec<NoteInfo> = Vec::with_capacity(infos.len());
    for &i in &by_id {
        sorted_infos.push(infos[i].clone());
    }

    LaneSnapshot {
        source,
        mute: lane.mute,
        mixer_channel: usize::try_from(lane.mixer_channel.clamp(0, LAST_MIXER_CHANNEL))
            .unwrap_or(0),
        midi_channel: u8::try_from(lane.midi_channel.clamp(1, 16) - 1).unwrap_or(0),
        volume: finite_or(lane.volume, 0.8),
        velocity: finite_or(lane.velocity, 100.0),
        pitch: finite_or(lane.pitch, 0.0),
        pan: finite_or(lane.pan, 0.0),
        root_note: lane.root_note,
        song_events: events.iter().any(|(_, _, shown)| !shown).then(|| {
            events
                .iter()
                .filter(|(_, _, shown)| *shown)
                .map(|(_, e, _)| *e)
                .collect()
        }),
        events: events.into_iter().map(|(_, e, _)| e).collect(),
        notes: sorted_infos.into(),
        has_glides,
        has_mpe,
        choke_group: lane.choke_group,
        tuning: lane.tuning.clone(),
    }
}

/// The pitch `note` plays at in the lane's scale, in 12-tone equal keys.
fn tuned_key(lane: &LaneDesc, note: &NoteDesc) -> f32 {
    let key = playback_midi(lane, note);
    f32::from(key) + key_shift(lane.tuning.as_deref(), i32::from(key))
}

fn finite_or(v: f32, fallback: f32) -> f32 {
    if v.is_finite() { v } else { fallback }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step_note(id: u32, step: i32) -> NoteDesc {
        NoteDesc {
            id,
            beat: f64::from(step) * 0.25,
            length: 0.25,
            source: NoteSource::Step { index: step },
            ..NoteDesc::default()
        }
    }

    fn one_lane(lane: LaneDesc) -> PatternSetSnapshot {
        let desc = PatternSetDesc {
            patterns: vec![PatternDesc {
                lanes: vec![lane],
                ..PatternDesc::default()
            }],
        };
        PatternSetSnapshot::build(&desc, &BuildOptions::default()).0
    }

    fn events(set: &PatternSetSnapshot) -> &[NoteEvent] {
        set.pattern(0).map_or(&[], |p| p.lanes()[0].events())
    }

    #[test]
    fn t9_step_roll_of_four() {
        let mut rolls = vec![1u8; 16];
        rolls[4] = 4;
        let set = one_lane(LaneDesc {
            notes: vec![step_note(1, 4)],
            step_rolls: rolls,
            ..LaneDesc::default()
        });
        let ev = events(&set);
        assert_eq!(ev.len(), 4);
        for (k, e) in ev.iter().enumerate() {
            let k = u32::try_from(k).unwrap();
            assert!((e.beat - (1.0 + 0.0625 * f64::from(k))).abs() < 1e-12);
            assert!((e.length - 0.053_75).abs() < 1e-12);
        }
        let v: Vec<f32> = ev.iter().map(|e| e.velocity).collect();
        assert!((v[0] - 79.0).abs() < 1e-4 && (v[1] - 86.0).abs() < 1e-4);
        assert!((v[2] - 93.0).abs() < 1e-4 && (v[3] - 100.0).abs() < 1e-4);
    }

    #[test]
    fn t10_t11_roll_shapes() {
        let mut rolls = vec![1u8; 16];
        rolls[0] = 2;
        let set = one_lane(LaneDesc {
            notes: vec![step_note(1, 0)],
            step_rolls: rolls,
            ..LaneDesc::default()
        });
        let ev = events(&set);
        assert_eq!(ev.len(), 2);
        assert!((ev[1].beat - 0.125).abs() < 1e-12);
        assert!((ev[0].length - 0.1075).abs() < 1e-12);
        assert!((ev[0].velocity - 100.0).abs() < 1e-4 && (ev[1].velocity - 82.0).abs() < 1e-4);

        let set = one_lane(LaneDesc {
            notes: vec![NoteDesc {
                id: 7,
                beat: 1.0,
                length: 1.0,
                repeat: 3,
                ..NoteDesc::default()
            }],
            ..LaneDesc::default()
        });
        let ev = events(&set);
        assert_eq!(ev.len(), 3);
        assert!((ev[1].beat - (1.0 + 1.0 / 3.0)).abs() < 1e-12);
        assert!((ev[2].beat - (1.0 + 2.0 / 3.0)).abs() < 1e-12);
        assert!((ev[0].length - 0.286_666_666_666_666_7).abs() < 1e-9);
        assert!((ev[0].velocity - 81.333_33).abs() < 1e-3);
        assert!((ev[1].velocity - 90.666_67).abs() < 1e-3);
        assert!((ev[2].velocity - 100.0).abs() < 1e-3);
    }

    #[test]
    fn t12_step_pitch() {
        let mut pitches = vec![0.0f32; 16];
        pitches[4] = 2.4;
        let mut note = step_note(1, 4);
        note.midi = 90;
        let set = one_lane(LaneDesc {
            root_note: 36,
            notes: vec![note],
            step_pitches: pitches,
            ..LaneDesc::default()
        });
        assert_eq!(events(&set)[0].midi, 38);
    }

    /// As in 1.x: a step note plays the
    /// lane root plus its step pitch whatever stale MIDI note it carries; a step pitch of -12
    /// plays an octave down; a piano-roll note keeps its own MIDI note.
    #[test]
    fn a_step_note_ignores_its_stale_midi_and_a_piano_roll_note_keeps_it() {
        let mut note = step_note(1, 0);
        note.midi = 36;
        let lane = |pitch: f32, notes: Vec<NoteDesc>| {
            let mut pitches = vec![0.0f32; 16];
            pitches[0] = pitch;
            one_lane(LaneDesc {
                root_note: 60,
                notes,
                step_pitches: pitches,
                ..LaneDesc::default()
            })
        };
        assert_eq!(events(&lane(0.0, vec![note.clone()]))[0].midi, 60);
        assert_eq!(events(&lane(-12.0, vec![note]))[0].midi, 48);
        let roll = NoteDesc {
            id: 2,
            beat: 0.0,
            length: 0.25,
            midi: 36,
            source: NoteSource::PianoRoll,
            ..NoteDesc::default()
        };
        assert_eq!(events(&lane(-12.0, vec![roll]))[0].midi, 36);
    }

    #[test]
    fn slice_overrides_and_exact_occurrences() {
        let mut rolls = vec![1u8; 16];
        rolls[2] = 2;
        let set = one_lane(LaneDesc {
            notes: vec![step_note(1, 2)],
            step_rolls: rolls.clone(),
            slice_overrides: vec![SliceOverride {
                step: 2,
                slice: 1,
                pan: Some(-0.5),
                velocity: Some(64.0),
            }],
            ..LaneDesc::default()
        });
        let ev = events(&set);
        assert!((ev[1].pan + 0.5).abs() < 1e-6 && (ev[1].velocity - 64.0).abs() < 1e-6);
        // Two notes in the cell with stepRolls 2: imported exact roll, no expansion.
        let mut a = step_note(1, 2);
        let mut b = step_note(2, 2);
        a.beat = 0.5;
        b.beat = 0.625;
        let set = one_lane(LaneDesc {
            notes: vec![a, b],
            step_rolls: rolls,
            ..LaneDesc::default()
        });
        assert_eq!(events(&set).len(), 2);
    }

    #[test]
    fn slide_source_and_legato_links() {
        let set = one_lane(LaneDesc {
            notes: vec![
                NoteDesc {
                    id: 1,
                    beat: 0.0,
                    length: 1.0,
                    ..NoteDesc::default()
                },
                NoteDesc {
                    id: 2,
                    beat: 1.0,
                    length: 0.5,
                    midi: 72,
                    slide: true,
                    ..NoteDesc::default()
                },
                NoteDesc {
                    id: 3,
                    beat: 2.0,
                    length: 1.0,
                    ..NoteDesc::default()
                },
                NoteDesc {
                    id: 4,
                    beat: 3.0,
                    length: 0.5,
                    ..NoteDesc::default()
                },
            ],
            connections: vec![ConnectionDesc {
                from: 3,
                to: 4,
                ..ConnectionDesc::default()
            }],
            ..LaneDesc::default()
        });
        let ev = events(&set);
        assert_eq!(ev[1].slide_source, Some(1));
        assert!(ev[2].legato_out && ev[3].legato_in == Some(3));
        let lane = &set.pattern(0).unwrap().lanes()[0];
        assert!(lane.has_glides);
        assert_eq!(lane.note(3).unwrap().glides.len(), 1);
    }

    #[test]
    fn probability_is_deterministic() {
        let notes: Vec<NoteDesc> = (0..200)
            .map(|i| NoteDesc {
                id: i,
                beat: f64::from(i % 16) * 0.25,
                probability: 0.5,
                ..NoteDesc::default()
            })
            .collect();
        let lane = LaneDesc {
            notes,
            ..LaneDesc::default()
        };
        let a = one_lane(lane.clone());
        let b = one_lane(lane.clone());
        assert_eq!(events(&a), events(&b));
        let kept = events(&a).len();
        assert!((60..140).contains(&kept), "kept {kept}");
        let desc = PatternSetDesc {
            patterns: vec![PatternDesc {
                lanes: vec![lane],
                ..PatternDesc::default()
            }],
        };
        let legacy = BuildOptions {
            honour_probability: false,
            ..BuildOptions::default()
        };
        let (all, _) = PatternSetSnapshot::build(&desc, &legacy);
        assert_eq!(events(&all).len(), 200);
    }

    #[test]
    fn groove_and_nudge_move_step_notes() {
        let set = PatternSetSnapshot::build(
            &PatternSetDesc {
                patterns: vec![PatternDesc {
                    lanes: vec![LaneDesc {
                        notes: vec![step_note(1, 1), step_note(2, 2), {
                            let mut n = step_note(3, 3);
                            n.nudge_beats = 1.0;
                            n
                        }],
                        ..LaneDesc::default()
                    }],
                    groove: Groove {
                        swing8: 1.0 / 6.0,
                        swing16: 1.0 / 12.0,
                    },
                    ..PatternDesc::default()
                }],
            },
            &BuildOptions::default(),
        )
        .0;
        let ev = events(&set);
        assert!((ev[0].beat - (0.25 + 1.0 / 12.0)).abs() < 1e-12);
        assert!((ev[1].beat - (0.5 + 1.0 / 6.0)).abs() < 1e-12);
        assert!((ev[2].beat - (0.75 + 1.0 / 12.0 + 1.0 / 12.0 + MAX_NUDGE_BEATS)).abs() < 1e-12);
    }

    #[test]
    fn m2_m3_mixer_order() {
        let mut mixer = vec![MixerChannelDesc::default(); MIXER_CHANNELS];
        mixer[2].sends = vec![(1, 1.0)];
        mixer[1].sends = vec![(0, 1.0)];
        let m = MixerSnapshot::build(&mixer);
        let pos = |c: u8| m.order.iter().position(|&x| x == c).unwrap();
        assert!(pos(2) < pos(1));
        assert!(!m.cyclic);
        mixer[1].sends = vec![(2, 1.0)];
        let m = MixerSnapshot::build(&mixer);
        assert!(m.cyclic);
        assert_eq!(m.order.len(), 63);
        let mut sorted = m.order.to_vec();
        sorted.sort_unstable();
        assert_eq!(sorted, (1..=63).collect::<Vec<u8>>());
    }

    #[test]
    fn trim_frames() {
        let p = SamplerParams {
            start_offset: 0.1,
            end_trim: 0.5,
            loop_start: 0.2,
            loop_end: 0.4,
            ..SamplerParams::default()
        };
        let t = Trim::new(1000, &p);
        assert_eq!((t.start, t.end), (100, 500));
        assert_eq!((t.loop_start, t.loop_end), (200, 400));
    }
}
