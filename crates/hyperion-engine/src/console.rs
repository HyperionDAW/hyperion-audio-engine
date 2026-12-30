//! Console stages of a track: the Advanced Mixer's channel processing, run by the engine
//! itself around the insert chain. They use no insert slot and add no latency.
//!
//! The input stage runs in front of the insert chain (on an instrument track: behind the
//! instrument): trim, polarity, high-pass, low-pass and drive. The EQ and the dynamics run
//! behind the chain, in the order the strip asks for.
//!
//! A track without [`TrackDesc::console`](crate::session::TrackDesc::console) has no console
//! state and does no console work. With one, a stage that is off and at rest costs one check
//! per block. Every move is smoothed: gains ramp over the block, filter coefficients ramp over
//! [`RAMP_SECONDS`], and switching a filter on or off ramps it from or to a pass-through.
//!
//! The compressor detects on the track's own signal, or, keyed ([`ConsoleComp::keyed`]), on
//! the track's sidechain input: the sidechain routes into the track, averaged over them, the
//! same key a keyed insert of the track hears. Without a sidechain route the key is silence
//! and a keyed compressor does not reduce.

mod drive;
mod post;

use hyperion_core::{AudioView, AudioViewMut};
use hyperion_dsp::biquad::{BiquadCoeffs, BiquadShape, RampedBiquad};

/// Lowest trim in dB.
pub const TRIM_DB_MIN: f32 = -24.0;
/// Highest trim in dB (the chain input gain's limit, linear 8).
pub const TRIM_DB_MAX: f32 = 18.0;
/// Number of EQ bands.
pub const EQ_BANDS: usize = 4;
/// How long a filter takes to reach new settings, in seconds.
pub const RAMP_SECONDS: f64 = 0.02;
/// Gain of the drive at full amount, in dB, in front of its soft clipper.
pub const DRIVE_DB_MAX: f32 = 24.0;

/// Channels with their own filter state; further channels get the gains only.
const CHANNELS: usize = 2;
/// Q of the two sections of a fourth-order Butterworth filter.
const BUTTERWORTH_4: [f32; 2] = [0.541_196_1, 1.306_563];
/// Q of a second-order Butterworth filter.
const BUTTERWORTH_2: f32 = core::f32::consts::FRAC_1_SQRT_2;
/// Share of the drive knob over which the clipped signal fades in.
const DRIVE_FADE: f32 = 0.25;

/// Polarity inversion of the input stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConsolePhase {
    /// No inversion.
    #[default]
    Off,
    /// Left channel inverted.
    Left,
    /// Right channel inverted.
    Right,
    /// Both channels inverted.
    Both,
}

/// Character of the input stage's drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConsoleCharacter {
    /// Clean soft clip.
    #[default]
    Clean,
    /// Tube: asymmetric, adds even harmonics.
    Tube,
    /// Tape: rounder knee and a softer top end as the drive rises.
    Tape,
    /// Transformer: the low end saturates first.
    Transformer,
}

/// Shape of one EQ band.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleBandKind {
    /// Low shelf.
    LowShelf,
    /// Bell.
    Bell,
    /// High shelf.
    HighShelf,
}

/// Order of the EQ and the dynamics behind the insert chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConsoleOrder {
    /// EQ, then dynamics.
    #[default]
    EqThenDyn,
    /// Dynamics, then EQ.
    DynThenEq,
}

/// Input stage settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConsoleInput {
    /// Polarity, filters and drive run (the trim applies either way).
    pub on: bool,
    /// Polarity inversion.
    pub phase: ConsolePhase,
    /// High-pass filter on.
    pub hpf_on: bool,
    /// High-pass cutoff, 20..=1000 Hz.
    pub hpf_hz: f32,
    /// High-pass slope, 12 or 24 dB/octave.
    pub hpf_slope: u8,
    /// Low-pass filter on.
    pub lpf_on: bool,
    /// Low-pass cutoff, 1000..=20000 Hz.
    pub lpf_hz: f32,
    /// Low-pass slope, 12 or 24 dB/octave.
    pub lpf_slope: u8,
    /// Drive amount, 0..=1 (0: none).
    pub drive: f32,
    /// Drive character.
    pub character: ConsoleCharacter,
}

/// One EQ band.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConsoleBand {
    /// The band runs.
    pub on: bool,
    /// Shape.
    pub kind: ConsoleBandKind,
    /// Frequency, 20..=20000 Hz.
    pub hz: f32,
    /// Gain, -18..=18 dB.
    pub gain_db: f32,
    /// Q, 0.1..=10.
    pub q: f32,
}

/// Four-band EQ.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConsoleEq {
    /// The stage runs.
    pub on: bool,
    /// The bands.
    pub bands: [ConsoleBand; EQ_BANDS],
}

/// Gate / expander.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConsoleGate {
    /// The gate runs.
    pub on: bool,
    /// Threshold, -80..=0 dB.
    pub threshold_db: f32,
    /// Attenuation when closed, -80..=0 dB.
    pub range_db: f32,
    /// Attack, 0.01..=100 ms.
    pub attack_ms: f32,
    /// Release, 1..=2000 ms.
    pub release_ms: f32,
}

/// Compressor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConsoleComp {
    /// The compressor runs.
    pub on: bool,
    /// Threshold, -60..=0 dB.
    pub threshold_db: f32,
    /// Ratio, 1..=20.
    pub ratio: f32,
    /// Attack, 0.01..=300 ms.
    pub attack_ms: f32,
    /// Release, 1..=3000 ms.
    pub release_ms: f32,
    /// Knee, 0..=24 dB.
    pub knee_db: f32,
    /// Makeup gain, -12..=24 dB.
    pub makeup_db: f32,
    /// Detects on the track's sidechain input (a sidechain route into the track) instead of
    /// its own signal.
    pub keyed: bool,
}

/// Gate and compressor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConsoleDyn {
    /// Gate / expander.
    pub gate: ConsoleGate,
    /// Compressor.
    pub comp: ConsoleComp,
}

/// The console stages of one track.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConsoleDesc {
    /// Input trim in dB ([`TRIM_DB_MIN`]..=[`TRIM_DB_MAX`]); applies whether
    /// [`ConsoleInput::on`] or not.
    pub trim_db: f32,
    /// Input stage (in front of the insert chain).
    pub input: ConsoleInput,
    /// EQ (behind the insert chain).
    pub eq: ConsoleEq,
    /// Dynamics (behind the insert chain).
    pub dynamics: ConsoleDyn,
    /// Order of the EQ and the dynamics.
    pub order: ConsoleOrder,
}

impl Default for ConsoleDesc {
    fn default() -> Self {
        let band = |kind, hz, q| ConsoleBand {
            on: true,
            kind,
            hz,
            gain_db: 0.0,
            q,
        };
        Self {
            trim_db: 0.0,
            input: ConsoleInput {
                on: false,
                phase: ConsolePhase::Off,
                hpf_on: false,
                hpf_hz: 80.0,
                hpf_slope: 12,
                lpf_on: false,
                lpf_hz: 18_000.0,
                lpf_slope: 12,
                drive: 0.0,
                character: ConsoleCharacter::Clean,
            },
            eq: ConsoleEq {
                on: false,
                bands: [
                    band(ConsoleBandKind::LowShelf, 100.0, 0.71),
                    band(ConsoleBandKind::Bell, 400.0, 1.0),
                    band(ConsoleBandKind::Bell, 2_500.0, 1.0),
                    band(ConsoleBandKind::HighShelf, 8_000.0, 0.71),
                ],
            },
            dynamics: ConsoleDyn {
                gate: ConsoleGate {
                    on: false,
                    threshold_db: -50.0,
                    range_db: -40.0,
                    attack_ms: 1.0,
                    release_ms: 100.0,
                },
                comp: ConsoleComp {
                    on: false,
                    threshold_db: -18.0,
                    ratio: 4.0,
                    attack_ms: 10.0,
                    release_ms: 120.0,
                    knee_db: 6.0,
                    makeup_db: 0.0,
                    keyed: false,
                },
            },
            order: ConsoleOrder::EqThenDyn,
        }
    }
}

/// One console value a live change sets ([`TrackChange::Console`]). Switches take 0 or 1,
/// choices their position in their enum, numbers are clamped to the field's range.
///
/// [`TrackChange::Console`]: crate::plan::TrackChange::Console
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[allow(
    missing_docs,
    reason = "one variant per field of ConsoleDesc, named after it"
)]
pub enum ConsoleParam {
    InputOn,
    TrimDb,
    Phase,
    HpfOn,
    HpfHz,
    HpfSlope,
    LpfOn,
    LpfHz,
    LpfSlope,
    Drive,
    DriveCharacter,
    EqOn,
    /// Band 0..4.
    BandOn(u8),
    BandKind(u8),
    BandHz(u8),
    BandGainDb(u8),
    BandQ(u8),
    GateOn,
    GateThresholdDb,
    GateRangeDb,
    GateAttackMs,
    GateReleaseMs,
    CompOn,
    CompThresholdDb,
    CompRatio,
    CompAttackMs,
    CompReleaseMs,
    CompKneeDb,
    CompMakeupDb,
    Order,
}

/// The span a modulation depth covers for one console number: a depth of 1 moves
/// the value across the whole span, on a logarithmic scale for frequencies, times and the
/// ratio, linearly for levels and the drive.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConsoleRange {
    /// Lowest value.
    pub min: f32,
    /// Highest value.
    pub max: f32,
    /// The span is logarithmic (`min` above 0).
    pub log: bool,
}

impl ConsoleRange {
    const fn linear(min: f32, max: f32) -> Option<Self> {
        Some(Self {
            min,
            max,
            log: false,
        })
    }

    const fn log(min: f32, max: f32) -> Option<Self> {
        Some(Self {
            min,
            max,
            log: true,
        })
    }

    /// Where `value` sits in the span, `0..=1`.
    #[must_use]
    pub fn position(self, value: f32) -> f32 {
        let t = if self.log {
            (value.max(self.min).ln() - self.min.ln()) / (self.max.ln() - self.min.ln())
        } else {
            (value - self.min) / (self.max - self.min)
        };
        if t.is_finite() {
            t.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// The value at `position` (`0..=1`, clamped) in the span.
    #[must_use]
    pub fn value_at(self, position: f32) -> f32 {
        let t = if position.is_finite() {
            position.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if self.log {
            (self.min.ln() + t * (self.max.ln() - self.min.ln())).exp()
        } else {
            self.min + t * (self.max - self.min)
        }
    }

    /// `value` moved by `amount` spans (a modulation sum), kept inside the span.
    #[must_use]
    pub fn offset(self, value: f32, amount: f32) -> f32 {
        self.value_at(self.position(value) + amount)
    }
}

impl ConsoleParam {
    /// The span a modulation moves this value across; `None` for switches and choices, which
    /// are not modulation targets.
    #[must_use]
    pub const fn modulation_range(self) -> Option<ConsoleRange> {
        match self {
            Self::TrimDb => ConsoleRange::linear(TRIM_DB_MIN, TRIM_DB_MAX),
            Self::HpfHz => ConsoleRange::log(20.0, 1_000.0),
            Self::LpfHz => ConsoleRange::log(1_000.0, 20_000.0),
            Self::Drive => ConsoleRange::linear(0.0, 1.0),
            Self::BandHz(_) => ConsoleRange::log(20.0, 20_000.0),
            Self::BandGainDb(_) => ConsoleRange::linear(-18.0, 18.0),
            Self::BandQ(_) => ConsoleRange::log(0.1, 10.0),
            Self::GateThresholdDb | Self::GateRangeDb => ConsoleRange::linear(-80.0, 0.0),
            Self::GateAttackMs => ConsoleRange::log(0.01, 100.0),
            Self::GateReleaseMs => ConsoleRange::log(1.0, 2_000.0),
            Self::CompThresholdDb => ConsoleRange::linear(-60.0, 0.0),
            Self::CompRatio => ConsoleRange::log(1.0, 20.0),
            Self::CompAttackMs => ConsoleRange::log(0.01, 300.0),
            Self::CompReleaseMs => ConsoleRange::log(1.0, 3_000.0),
            Self::CompKneeDb => ConsoleRange::linear(0.0, 24.0),
            Self::CompMakeupDb => ConsoleRange::linear(-12.0, 24.0),
            Self::InputOn
            | Self::Phase
            | Self::HpfOn
            | Self::HpfSlope
            | Self::LpfOn
            | Self::LpfSlope
            | Self::DriveCharacter
            | Self::EqOn
            | Self::BandOn(_)
            | Self::BandKind(_)
            | Self::GateOn
            | Self::CompOn
            | Self::Order => None,
        }
    }
}

fn pick<T: Copy>(options: &[T], value: f32) -> Option<T> {
    let index = value.round();
    if index < 0.0 {
        return None;
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "checked"
    )]
    options.get(index as usize).copied()
}

fn slope(value: f32) -> u8 {
    if value >= 18.0 { 24 } else { 12 }
}

impl ConsoleDesc {
    /// Sets one value: numbers are clamped to the field's range, switches are on above 0.5,
    /// choices take the nearest position. Returns `false` (and changes nothing) for a value
    /// that is not finite, a choice outside its enum or a band outside 0..4. Real-time safe.
    pub fn set(&mut self, param: ConsoleParam, value: f32) -> bool {
        if !value.is_finite() {
            return false;
        }
        let on = value > 0.5;
        let input = &mut self.input;
        let gate = &mut self.dynamics.gate;
        let comp = &mut self.dynamics.comp;
        let band = |b: u8| usize::from(b).min(EQ_BANDS);
        match param {
            ConsoleParam::InputOn => input.on = on,
            ConsoleParam::TrimDb => self.trim_db = value.clamp(TRIM_DB_MIN, TRIM_DB_MAX),
            ConsoleParam::Phase => {
                let phases = [
                    ConsolePhase::Off,
                    ConsolePhase::Left,
                    ConsolePhase::Right,
                    ConsolePhase::Both,
                ];
                let Some(phase) = pick(&phases, value) else {
                    return false;
                };
                input.phase = phase;
            }
            ConsoleParam::HpfOn => input.hpf_on = on,
            ConsoleParam::HpfHz => input.hpf_hz = value.clamp(20.0, 1_000.0),
            ConsoleParam::HpfSlope => input.hpf_slope = slope(value),
            ConsoleParam::LpfOn => input.lpf_on = on,
            ConsoleParam::LpfHz => input.lpf_hz = value.clamp(1_000.0, 20_000.0),
            ConsoleParam::LpfSlope => input.lpf_slope = slope(value),
            ConsoleParam::Drive => input.drive = value.clamp(0.0, 1.0),
            ConsoleParam::DriveCharacter => {
                let characters = [
                    ConsoleCharacter::Clean,
                    ConsoleCharacter::Tube,
                    ConsoleCharacter::Tape,
                    ConsoleCharacter::Transformer,
                ];
                let Some(character) = pick(&characters, value) else {
                    return false;
                };
                input.character = character;
            }
            ConsoleParam::EqOn => self.eq.on = on,
            ConsoleParam::BandOn(b)
            | ConsoleParam::BandKind(b)
            | ConsoleParam::BandHz(b)
            | ConsoleParam::BandGainDb(b)
            | ConsoleParam::BandQ(b) => {
                let Some(band) = self.eq.bands.get_mut(band(b)) else {
                    return false;
                };
                match param {
                    ConsoleParam::BandOn(_) => band.on = on,
                    ConsoleParam::BandKind(_) => {
                        let kinds = [
                            ConsoleBandKind::LowShelf,
                            ConsoleBandKind::Bell,
                            ConsoleBandKind::HighShelf,
                        ];
                        let Some(kind) = pick(&kinds, value) else {
                            return false;
                        };
                        band.kind = kind;
                    }
                    ConsoleParam::BandHz(_) => band.hz = value.clamp(20.0, 20_000.0),
                    ConsoleParam::BandGainDb(_) => band.gain_db = value.clamp(-18.0, 18.0),
                    _ => band.q = value.clamp(0.1, 10.0),
                }
            }
            ConsoleParam::GateOn => gate.on = on,
            ConsoleParam::GateThresholdDb => gate.threshold_db = value.clamp(-80.0, 0.0),
            ConsoleParam::GateRangeDb => gate.range_db = value.clamp(-80.0, 0.0),
            ConsoleParam::GateAttackMs => gate.attack_ms = value.clamp(0.01, 100.0),
            ConsoleParam::GateReleaseMs => gate.release_ms = value.clamp(1.0, 2_000.0),
            ConsoleParam::CompOn => comp.on = on,
            ConsoleParam::CompThresholdDb => comp.threshold_db = value.clamp(-60.0, 0.0),
            ConsoleParam::CompRatio => comp.ratio = value.clamp(1.0, 20.0),
            ConsoleParam::CompAttackMs => comp.attack_ms = value.clamp(0.01, 300.0),
            ConsoleParam::CompReleaseMs => comp.release_ms = value.clamp(1.0, 3_000.0),
            ConsoleParam::CompKneeDb => comp.knee_db = value.clamp(0.0, 24.0),
            ConsoleParam::CompMakeupDb => comp.makeup_db = value.clamp(-12.0, 24.0),
            ConsoleParam::Order => {
                let orders = [ConsoleOrder::EqThenDyn, ConsoleOrder::DynThenEq];
                let Some(order) = pick(&orders, value) else {
                    return false;
                };
                self.order = order;
            }
        }
        true
    }

    /// The value of a number ([`ConsoleParam::modulation_range`] is `Some`); `None` for a
    /// switch, a choice or a band outside 0..4.
    #[must_use]
    pub fn number(&self, param: ConsoleParam) -> Option<f32> {
        let input = &self.input;
        let gate = &self.dynamics.gate;
        let comp = &self.dynamics.comp;
        let band = |b: u8| self.eq.bands.get(usize::from(b));
        Some(match param {
            ConsoleParam::TrimDb => self.trim_db,
            ConsoleParam::HpfHz => input.hpf_hz,
            ConsoleParam::LpfHz => input.lpf_hz,
            ConsoleParam::Drive => input.drive,
            ConsoleParam::BandHz(b) => band(b)?.hz,
            ConsoleParam::BandGainDb(b) => band(b)?.gain_db,
            ConsoleParam::BandQ(b) => band(b)?.q,
            ConsoleParam::GateThresholdDb => gate.threshold_db,
            ConsoleParam::GateRangeDb => gate.range_db,
            ConsoleParam::GateAttackMs => gate.attack_ms,
            ConsoleParam::GateReleaseMs => gate.release_ms,
            ConsoleParam::CompThresholdDb => comp.threshold_db,
            ConsoleParam::CompRatio => comp.ratio,
            ConsoleParam::CompAttackMs => comp.attack_ms,
            ConsoleParam::CompReleaseMs => comp.release_ms,
            ConsoleParam::CompKneeDb => comp.knee_db,
            ConsoleParam::CompMakeupDb => comp.makeup_db,
            ConsoleParam::InputOn
            | ConsoleParam::Phase
            | ConsoleParam::HpfOn
            | ConsoleParam::HpfSlope
            | ConsoleParam::LpfOn
            | ConsoleParam::LpfSlope
            | ConsoleParam::DriveCharacter
            | ConsoleParam::EqOn
            | ConsoleParam::BandOn(_)
            | ConsoleParam::BandKind(_)
            | ConsoleParam::GateOn
            | ConsoleParam::CompOn
            | ConsoleParam::Order => return None,
        })
    }

    /// The same settings with every number brought into its range (a value that is not
    /// finite takes the default's).
    #[must_use]
    pub fn sanitized(mut self) -> Self {
        let d = Self::default();
        let fix =
            |v: f32, d: f32, lo: f32, hi: f32| if v.is_finite() { v.clamp(lo, hi) } else { d };
        self.trim_db = fix(self.trim_db, 0.0, TRIM_DB_MIN, TRIM_DB_MAX);
        let i = &mut self.input;
        i.hpf_hz = fix(i.hpf_hz, d.input.hpf_hz, 20.0, 1_000.0);
        i.lpf_hz = fix(i.lpf_hz, d.input.lpf_hz, 1_000.0, 20_000.0);
        i.hpf_slope = slope(f32::from(i.hpf_slope));
        i.lpf_slope = slope(f32::from(i.lpf_slope));
        i.drive = fix(i.drive, 0.0, 0.0, 1.0);
        for (b, db) in self.eq.bands.iter_mut().zip(d.eq.bands) {
            b.hz = fix(b.hz, db.hz, 20.0, 20_000.0);
            b.gain_db = fix(b.gain_db, 0.0, -18.0, 18.0);
            b.q = fix(b.q, db.q, 0.1, 10.0);
        }
        let (g, dg) = (&mut self.dynamics.gate, d.dynamics.gate);
        g.threshold_db = fix(g.threshold_db, dg.threshold_db, -80.0, 0.0);
        g.range_db = fix(g.range_db, dg.range_db, -80.0, 0.0);
        g.attack_ms = fix(g.attack_ms, dg.attack_ms, 0.01, 100.0);
        g.release_ms = fix(g.release_ms, dg.release_ms, 1.0, 2_000.0);
        let (c, dc) = (&mut self.dynamics.comp, d.dynamics.comp);
        c.threshold_db = fix(c.threshold_db, dc.threshold_db, -60.0, 0.0);
        c.ratio = fix(c.ratio, dc.ratio, 1.0, 20.0);
        c.attack_ms = fix(c.attack_ms, dc.attack_ms, 0.01, 300.0);
        c.release_ms = fix(c.release_ms, dc.release_ms, 1.0, 3_000.0);
        c.knee_db = fix(c.knee_db, dc.knee_db, 0.0, 24.0);
        c.makeup_db = fix(c.makeup_db, dc.makeup_db, -12.0, 24.0);
        self
    }
}

fn db_to_gain(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// A filter of up to two biquad sections per channel whose coefficients ramp to their targets.
#[derive(Debug, Clone, Copy, Default)]
struct RampedFilter {
    sections: [[RampedBiquad; 2]; CHANNELS],
}

impl RampedFilter {
    /// Ramps section `s` of every channel towards `c` over `ramp` samples.
    fn target(&mut self, s: usize, c: BiquadCoeffs, ramp: i32) {
        for channel in &mut self.sections {
            channel[s].set_target(c, ramp);
        }
    }

    fn snap(&mut self, s: usize, c: BiquadCoeffs) {
        for channel in &mut self.sections {
            channel[s].snap_to(c);
        }
    }

    /// Nothing to do: both sections pass the signal through and hold no state.
    fn at_rest(&self) -> bool {
        self.sections
            .iter()
            .flatten()
            .all(RampedBiquad::is_identity_at_rest)
    }

    fn reset(&mut self) {
        for section in self.sections.iter_mut().flatten() {
            section.reset();
        }
    }

    fn process(&mut self, channel: usize, samples: &mut [f32]) {
        let Some(sections) = self.sections.get_mut(channel) else {
            return;
        };
        for section in sections {
            if section.is_identity_at_rest() {
                continue;
            }
            for s in samples.iter_mut() {
                *s = section.process(*s);
            }
        }
    }
}

/// The running console stages of one track in a plan. Holds no heap memory: built with the
/// plan (boxed there), changed and run on the audio thread.
#[derive(Debug, Clone)]
pub(crate) struct ConsoleRt {
    /// The settings in use: [`Self::base`] with this block's modulation.
    desc: ConsoleDesc,
    /// The unmodulated settings: the plan's, moved by live changes.
    base: ConsoleDesc,
    sample_rate: f64,
    /// Gain of each channel at the end of the last block: trim and polarity.
    gain: [f32; CHANNELS],
    /// Samples left of a start ramp ([`ConsoleRt::start_from`]): the gains reach their
    /// targets over this many samples instead of over one block.
    start_left: usize,
    hpf: RampedFilter,
    lpf: RampedFilter,
    /// Drive gain in front of the clipper (linear) and the clipped share, at the end of the
    /// last block.
    drive_gain: f32,
    drive_wet: f32,
    /// The drive's character in the last block; a change cross-fades over one block.
    drive_character: ConsoleCharacter,
    /// Filter memory of the drive's characters.
    drive_state: drive::DriveState,
    /// Level compensation behind the curve (linear) at the end of the last block.
    drive_makeup: f32,
    /// EQ, gate and compressor.
    post: post::PostStages,
    /// Level of the last block right after trim and polarity (the strip's input meter).
    input_level: InputLevel,
}

/// One block's level at a meter point: the peak and the sum of squares of the first two
/// channels (a mono signal counts on both), over `frames` frames.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct InputLevel {
    /// Absolute peak of each channel.
    pub(crate) peak: [f32; CHANNELS],
    /// Sum of the squared samples of each channel.
    pub(crate) sum_sq: [f32; CHANNELS],
    /// Frames the sums cover.
    pub(crate) frames: u32,
}

impl InputLevel {
    /// The level of the first two channels of `main`. Real-time safe.
    pub(crate) fn measure(main: &AudioViewMut<'_>) -> Self {
        let channels = main.num_channels();
        let mut level = Self {
            frames: u32::try_from(main.frames()).unwrap_or(u32::MAX),
            ..Self::default()
        };
        if channels == 0 {
            return level;
        }
        for k in 0..CHANNELS {
            let samples = main.as_view().channel(k.min(channels - 1));
            let (mut peak, mut sum) = (0.0f32, 0.0f32);
            for s in samples {
                peak = peak.max(s.abs());
                sum += s * s;
            }
            level.peak[k] = peak;
            level.sum_sq[k] = sum;
        }
        level
    }
}

impl ConsoleRt {
    /// The stages of `desc`, already at their settings (nothing ramps in).
    pub(crate) fn new(desc: ConsoleDesc, sample_rate: f64) -> Self {
        let desc = desc.sanitized();
        let mut rt = Self {
            desc,
            base: desc,
            sample_rate: if sample_rate.is_finite() && sample_rate > 0.0 {
                sample_rate
            } else {
                48_000.0
            },
            gain: [1.0; CHANNELS],
            start_left: 0,
            hpf: RampedFilter::default(),
            lpf: RampedFilter::default(),
            drive_gain: 1.0,
            drive_wet: 0.0,
            drive_character: desc.input.character,
            drive_state: drive::DriveState::default(),
            drive_makeup: 1.0,
            post: post::PostStages::new(),
            input_level: InputLevel::default(),
        };
        rt.gain = rt.gain_targets();
        (rt.drive_gain, rt.drive_wet) = rt.drive_targets();
        rt.drive_makeup = drive::makeup(desc.input.character, rt.drive_amount());
        rt.retarget(0);
        rt.post.start_settled(&rt.desc);
        rt
    }

    /// Sets one value; the stages move to it smoothly. Real-time safe.
    pub(crate) fn set(&mut self, param: ConsoleParam, value: f32) -> bool {
        let order = self.desc.order;
        if !self.base.set(param, value) {
            return false;
        }
        // A modulated value follows on the next block ([`Self::modulate`]).
        self.desc.set(param, value);
        if self.desc.order != order {
            self.post.fade_from(order);
        }
        self.retarget(self.ramp());
        true
    }

    /// The unmodulated settings.
    pub(crate) fn base(&self) -> &ConsoleDesc {
        &self.base
    }

    /// Uses `effective` ([`Self::base`] with modulated numbers) for the next block of `frames`
    /// frames: the filters and the EQ reach it by the block's end, the trim and the drive
    /// ramp over the block as for any change. `effective` comes from
    /// [`ModulationState::effective_console`](crate::modulation::ModulationState::effective_console)
    /// over [`Self::base`], so its switches and choices are the base's. Real-time safe.
    pub(crate) fn modulate(&mut self, effective: &ConsoleDesc, frames: usize) {
        if *effective == self.desc {
            return;
        }
        let order = self.desc.order;
        self.desc = *effective;
        if self.desc.order != order {
            self.post.fade_from(order);
        }
        self.retarget(i32::try_from(frames).unwrap_or(i32::MAX).max(1));
    }

    /// Takes the running state of the same track's console in the previous plan, then moves
    /// smoothly to this plan's settings. Real-time safe.
    pub(crate) fn adopt(&mut self, old: &Self) {
        self.gain = old.gain;
        self.start_left = old.start_left;
        self.hpf = old.hpf;
        self.lpf = old.lpf;
        self.drive_gain = old.drive_gain;
        self.drive_wet = old.drive_wet;
        self.drive_character = old.drive_character;
        self.drive_state = old.drive_state;
        self.drive_makeup = old.drive_makeup;
        self.post = old.post;
        if old.desc.order != self.desc.order {
            self.post.fade_from(old.desc.order);
        }
        self.retarget(self.ramp());
    }

    /// A console that appears on a track that was already playing without one (the strip's
    /// first console block): it starts as a pass-through whose gain is `gain`, and every
    /// stage moves to its settings smoothly. The trim and polarity reach theirs over
    /// [`RAMP_SECONDS`] (at least one block), the filters, the EQ and the drive ramp in from a
    /// pass-through, and the gate and the compressor fade in over one block.
    ///
    /// `gain` is what the signal at the console's place was multiplied by before, relative to
    /// the new plan: 1 when nothing moved, or the chain input gain the console's trim takes
    /// over, so that the level stays where it was and then moves to the trim. Real-time safe.
    pub(crate) fn start_from(&mut self, gain: f32) {
        // Capped: a chain input gain of 0 in the new plan leaves nothing to scale anyway.
        let gain = if gain.is_finite() {
            gain.clamp(0.0, 64.0)
        } else {
            1.0
        };
        self.gain = [gain; CHANNELS];
        self.start_left = usize::try_from(self.ramp()).unwrap_or(1);
        for filter in [&mut self.hpf, &mut self.lpf] {
            filter.snap(0, BiquadCoeffs::IDENTITY);
            filter.snap(1, BiquadCoeffs::IDENTITY);
        }
        self.drive_gain = 1.0;
        self.drive_wet = 0.0;
        self.drive_state.clear();
        self.drive_makeup = 1.0;
        self.post.pass_through();
        self.retarget(self.ramp());
    }

    fn ramp(&self) -> i32 {
        #[allow(clippy::cast_possible_truncation, reason = "a few thousand samples")]
        let samples = (self.sample_rate * RAMP_SECONDS).round() as i32;
        samples.max(1)
    }

    fn gain_targets(&self) -> [f32; CHANNELS] {
        let trim = db_to_gain(self.desc.trim_db);
        let input = &self.desc.input;
        let (left, right) = match (input.on, input.phase) {
            (false, _) | (true, ConsolePhase::Off) => (1.0, 1.0),
            (true, ConsolePhase::Left) => (-1.0, 1.0),
            (true, ConsolePhase::Right) => (1.0, -1.0),
            (true, ConsolePhase::Both) => (-1.0, -1.0),
        };
        [trim * left, trim * right]
    }

    /// The drive amount in play (0..=1; 0 while the input stage is off).
    fn drive_amount(&self) -> f32 {
        if self.desc.input.on {
            self.desc.input.drive
        } else {
            0.0
        }
    }

    fn drive_targets(&self) -> (f32, f32) {
        let drive = self.drive_amount();
        (
            db_to_gain(drive * DRIVE_DB_MAX),
            (drive / DRIVE_FADE).min(1.0),
        )
    }

    /// Points the filters at the current settings, reaching them over `ramp` samples (0:
    /// at once). A filter that is off ramps to a pass-through.
    fn retarget(&mut self, ramp: i32) {
        let sr = self.sample_rate;
        let input = self.desc.input;
        let set = |filter: &mut RampedFilter, on: bool, hz: f32, slope: u8, shape| {
            let q = if slope >= 24 {
                BUTTERWORTH_4
            } else {
                [BUTTERWORTH_2, 0.0]
            };
            for (s, &q) in q.iter().enumerate() {
                let c = if on && q > 0.0 {
                    BiquadCoeffs::make(sr, hz, 0.0, q, shape)
                } else {
                    BiquadCoeffs::IDENTITY
                };
                if ramp > 0 {
                    filter.target(s, c, ramp);
                } else {
                    filter.snap(s, c);
                }
            }
        };
        set(
            &mut self.hpf,
            input.on && input.hpf_on,
            input.hpf_hz,
            input.hpf_slope,
            BiquadShape::HighPass,
        );
        set(
            &mut self.lpf,
            input.on && input.lpf_on,
            input.lpf_hz,
            input.lpf_slope,
            BiquadShape::LowPass,
        );
        self.post.retarget(&self.desc, sr, ramp);
    }

    /// Clears the filters' memory (a locate: the old position's signal does not ring on).
    pub(crate) fn reset(&mut self) {
        self.hpf.reset();
        self.lpf.reset();
        self.drive_state.clear();
        self.post.reset();
    }

    /// The EQ and the dynamics over one block, in place, in the strip's order. `key` is the
    /// track's sidechain input, which a keyed compressor detects on (`None`: silence).
    /// Real-time safe.
    pub(crate) fn output(&mut self, main: &mut AudioViewMut<'_>, key: Option<&AudioView<'_>>) {
        let desc = self.desc;
        let key = match key {
            Some(view) if desc.dynamics.comp.keyed && view.num_channels() > 0 => post::Key::new(
                view.channel(0),
                (view.num_channels() > 1).then(|| view.channel(1)),
            ),
            _ => post::Key::default(),
        };
        match main.num_channels() {
            0 => {}
            1 => self.post.process(&desc, main.channel_mut(0), None, key),
            _ => {
                let (left, right) = main.channel_pair_mut(0, 1);
                self.post.process(&desc, left, Some(right), key);
            }
        }
    }

    /// Gate and compressor gain reduction of the last block, in dB (0 or more).
    pub(crate) fn reduction(&self) -> (f32, f32) {
        self.post.reduction()
    }

    /// The level of the last block after trim and polarity (zero before the first block).
    pub(crate) fn input_level(&self) -> InputLevel {
        self.input_level
    }

    /// The input stage over one block, in place. Real-time safe.
    #[allow(
        clippy::float_cmp,
        reason = "exact: a gain that has reached its target is stored as that target"
    )]
    pub(crate) fn input(&mut self, main: &mut AudioViewMut<'_>) {
        let frames = main.frames();
        self.input_level = InputLevel::default();
        if frames == 0 {
            return;
        }
        // Trim and polarity: one gain per channel, ramped over the block (over the start ramp
        // while one runs).
        let targets = self.gain_targets();
        let channels = main.num_channels();
        if self.start_left > 0 {
            let left = self.start_left;
            let n = frames.min(left);
            #[allow(clippy::cast_precision_loss, reason = "ramp length")]
            let per_sample = 1.0 / left as f32;
            let mut delta = [0.0f32; CHANNELS];
            let mut reached = targets;
            for k in 0..CHANNELS {
                delta[k] = (targets[k] - self.gain[k]) * per_sample;
                #[allow(clippy::cast_precision_loss, reason = "block length")]
                if n < left {
                    reached[k] = self.gain[k] + delta[k] * n as f32;
                }
            }
            for ch in 0..channels {
                let k = ch.min(CHANNELS - 1);
                let mut g = self.gain[k];
                let samples = main.channel_mut(ch);
                for s in &mut samples[..n] {
                    g += delta[k];
                    *s *= g;
                }
                for s in &mut samples[n..] {
                    *s *= reached[k];
                }
            }
            self.start_left = left - n;
            self.gain = reached;
        } else if !(targets == self.gain && targets.iter().all(|g| *g == 1.0)) {
            #[allow(clippy::cast_precision_loss, reason = "block length")]
            let step = 1.0 / frames as f32;
            for ch in 0..channels {
                let k = ch.min(CHANNELS - 1);
                let (from, to) = (self.gain[k], targets[k]);
                let samples = main.channel_mut(ch);
                if from == to {
                    for s in samples.iter_mut() {
                        *s *= to;
                    }
                } else {
                    let delta = (to - from) * step;
                    let mut g = from;
                    for s in samples.iter_mut() {
                        g += delta;
                        *s *= g;
                    }
                }
            }
            self.gain = targets;
        }
        self.input_level = InputLevel::measure(main);

        // High-pass and low-pass.
        for filter in [&mut self.hpf, &mut self.lpf] {
            if filter.at_rest() {
                continue;
            }
            for ch in 0..channels.min(CHANNELS) {
                filter.process(ch, main.channel_mut(ch));
            }
        }

        // Drive: a gain into a saturating curve that takes half of that gain back out (in dB),
        // then a measured makeup that brings a -18 dBFS sine back to its own level, blended in
        // over the first quarter of the knob so that a small amount starts from the dry
        // signal.
        let (gain_to, wet_to) = self.drive_targets();
        let character = self.desc.input.character;
        let makeup_to = drive::makeup(character, self.drive_amount());
        if wet_to == 0.0 && self.drive_wet == 0.0 {
            self.drive_gain = gain_to;
            self.drive_makeup = makeup_to;
            if character != self.drive_character {
                self.drive_character = character;
                self.drive_state.clear();
            }
            return;
        }
        #[allow(clippy::cast_precision_loss, reason = "block length")]
        let step = 1.0 / frames as f32;
        if character == ConsoleCharacter::Clean && self.drive_character == character {
            // Clean keeps no state: the plain loop.
            for ch in 0..channels {
                let (mut gain, mut wet, mut makeup) =
                    (self.drive_gain, self.drive_wet, self.drive_makeup);
                let (dg, dw, dm) = (
                    (gain_to - gain) * step,
                    (wet_to - wet) * step,
                    (makeup_to - makeup) * step,
                );
                for s in main.channel_mut(ch).iter_mut() {
                    gain += dg;
                    wet += dw;
                    makeup += dm;
                    let clipped = (*s * gain).tanh() / gain.sqrt() * makeup;
                    *s += (clipped - *s) * wet;
                }
            }
        } else {
            let old = self.drive_character;
            let coeffs = drive::DriveCoeffs::new(self.desc.input.drive, self.sample_rate);
            if old != character {
                // The incoming character starts from rest on `drive_state`; the outgoing one
                // finishes on its own memory while its share falls over the block.
                let outgoing = core::mem::take(&mut self.drive_state);
                self.run_drive(
                    main,
                    old,
                    Some((character, outgoing)),
                    (gain_to, wet_to, makeup_to),
                    &coeffs,
                );
            } else {
                self.run_drive(main, character, None, (gain_to, wet_to, makeup_to), &coeffs);
            }
            self.drive_character = character;
        }
        self.drive_gain = gain_to;
        self.drive_wet = wet_to;
        self.drive_makeup = makeup_to;
    }

    /// The drive over one block in `character`, or, with `fade_to`, cross-fading from the old
    /// character (whose filter memory is passed along with it) to the current one, which runs
    /// on `self.drive_state`. `to` is the gain, the wet share and the makeup at the end of
    /// the block (the makeup moves from the outgoing character's to the incoming one's over
    /// a cross-fade). Channels past the second use Clean (no filter memory for them).
    /// Real-time safe.
    fn run_drive(
        &mut self,
        main: &mut AudioViewMut<'_>,
        character: ConsoleCharacter,
        fade_to: Option<(ConsoleCharacter, drive::DriveState)>,
        to: (f32, f32, f32),
        coeffs: &drive::DriveCoeffs,
    ) {
        let (gain_to, wet_to, makeup_to) = to;
        let frames = main.frames();
        #[allow(clippy::cast_precision_loss, reason = "block length")]
        let step = 1.0 / frames as f32;
        for ch in 0..main.num_channels() {
            let (mut gain, mut wet, mut makeup) =
                (self.drive_gain, self.drive_wet, self.drive_makeup);
            let (dg, dw, dm) = (
                (gain_to - gain) * step,
                (wet_to - wet) * step,
                (makeup_to - makeup) * step,
            );
            let stateful = ch < CHANNELS;
            let mut old_state = fade_to.map(|(_, state)| state);
            for (i, s) in main.channel_mut(ch).iter_mut().enumerate() {
                gain += dg;
                wet += dw;
                makeup += dm;
                let sg = gain.sqrt();
                let x = *s;
                let shaped = if !stateful {
                    (x * gain).tanh() / sg
                } else if let (Some((new, _)), Some(old)) = (fade_to, old_state.as_mut()) {
                    let from = drive::shape(character, x, gain, sg, ch, old, coeffs);
                    let to = drive::shape(new, x, gain, sg, ch, &mut self.drive_state, coeffs);
                    #[allow(clippy::cast_precision_loss, reason = "block length")]
                    let w = (i + 1) as f32 * step;
                    from + (to - from) * w
                } else {
                    drive::shape(character, x, gain, sg, ch, &mut self.drive_state, coeffs)
                };
                *s += (shaped * makeup - x) * wet;
            }
        }
    }
}

#[cfg(test)]
mod tests;
