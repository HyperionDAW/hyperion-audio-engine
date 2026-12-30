//! The input mixer: one strip per hardware input (or stereo pair) that shapes the device input
//! before anything else sees it.
//!
//! Matches HyperION 1.x behaviour: the strips process the raw
//! device input in place at the start of the block, and the processed block then feeds both
//! the recorder and the tracks that monitor an input. A strip with `record_dry` records the
//! raw input while monitoring hears the strip. The strips do not reach the master by
//! themselves: monitoring goes through a track
//! ([`TrackDesc::input_monitor`](crate::session::TrackDesc::input_monitor)).
//!
//! Per strip: input peak, then gain (linear `0..=4`), balance on stereo strips (a linear cut of
//! the other side, no boost: `left = gain * (1 - balance)` for a balance above 0), mute, then
//! output peak. Gains move over 5 ms. A mono strip is one port; nothing is summed. Phase
//! invert is new here (the legacy strip has none). A strip can have an effect chain
//! ([`InputChain`]): it runs between the input peak and the
//! gain, on the strip's two channels (a mono strip feeds both sides and takes the left one
//! back), with the chain's input gain, output gain and dry/wet mix; each slot has its own
//! wet/dry and power switch, both live ([`InputStripChange::SlotMix`],
//! [`InputStripChange::SlotEnabled`]; an off slot passes its input held back by its latency,
//! so the chain stays aligned). The mixer owns the chain's
//! processors: they are prepared when the mixer is built and released when it is dropped, both
//! off the audio thread.
//!
//! Recording alignment: a strip's chain makes
//! its recorded channels late by the chain latency (every slot counts, an off one too); a dry
//! strip and a strip without a chain are not late. The recorder's block holds every channel
//! back to the latest strip ([`InputMixerRt::record_latency`]), so all recorded channels stay
//! together, and the engine adds that delay to the recorder's input compensation. Monitoring
//! is not delayed.
//!
//! A strip's Monitor switch ([`InputStripChange::Monitor`], session state, on by default)
//! takes the strip out of the monitoring block only: a track hears a device input when its
//! [`TrackDesc::input_monitor`](crate::session::TrackDesc::input_monitor) names it AND the
//! strip on those channels has Monitor on; recording and the meters ignore the switch.
//!
//! [`input_mixer`] builds the audio-thread half ([`InputMixerRt`], attached with
//! [`Command::SetInputMixer`](crate::protocol::Command::SetInputMixer)) and the meter bank the
//! UI reads ([`InputMeters`]). Live changes go through
//! [`Command::SetInputStrip`](crate::protocol::Command::SetInputStrip).

use core::sync::atomic::Ordering;
use std::sync::Arc;

use hyperion_core::{
    AudioBuffer, AudioView, BusLayout, EventBuffer, PrepareInfo, ProcessContext, ProcessMode,
    ProcessStatus, Processor, ProcessorError, TransportInfo,
};
use hyperion_rt::AtomicF32;

use crate::mixer::dry_mix::{DryMix, sanitize_mix};
use crate::plan::bounded_latency;

/// Most strips of an input mixer.
pub const MAX_INPUT_STRIPS: usize = 32;
/// Largest strip gain (legacy).
pub const MAX_INPUT_GAIN: f32 = 4.0;
/// Seconds a gain change takes (the legacy 5 ms linear ramp).
const GAIN_RAMP_SECONDS: f64 = 0.005;
/// Seconds a meter needs to fall to a tenth after a peak.
const METER_RELEASE_SECONDS: f64 = 0.3;

/// One input strip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InputStripDesc {
    /// Identity for live changes and meters.
    pub id: u32,
    /// Device input channel of the strip (the left one of a stereo strip).
    pub left: u16,
    /// Right device input channel of a stereo strip; `None` for a mono strip.
    pub right: Option<u16>,
    /// Linear gain `0..=4`.
    pub gain: f32,
    /// Balance `-1..=1` of a stereo strip (no effect on a mono strip).
    pub balance: f32,
    /// The strip is silent (monitoring and recording, unless it records dry).
    pub muted: bool,
    /// Polarity inverted.
    pub phase_inverted: bool,
    /// Recording takes the raw input of the strip's channels; monitoring hears the strip.
    pub record_dry: bool,
}

impl InputStripDesc {
    /// A neutral mono strip on device input `channel`.
    #[must_use]
    pub fn mono(id: u32, channel: u16) -> Self {
        Self {
            id,
            left: channel,
            right: None,
            gain: 1.0,
            balance: 0.0,
            muted: false,
            phase_inverted: false,
            record_dry: false,
        }
    }

    /// A neutral stereo strip on device inputs `left` and `right`.
    #[must_use]
    pub fn stereo(id: u32, left: u16, right: u16) -> Self {
        Self {
            right: Some(right),
            ..Self::mono(id, left)
        }
    }
}

/// A live change of one strip.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum InputStripChange {
    /// Linear gain `0..=4` (smoothed).
    Gain(f32),
    /// Balance `-1..=1` (smoothed).
    Balance(f32),
    /// Mute.
    Mute(bool),
    /// Polarity.
    PhaseInvert(bool),
    /// Record the raw input.
    RecordDry(bool),
    /// Monitoring hears the strip (on when a mixer is built; a session switch, not in
    /// [`InputStripDesc`]). Off, the strip's channels are silent for every track that
    /// monitors them ([`TrackDesc::input_monitor`](crate::session::TrackDesc::input_monitor)
    /// still says which tracks those are); the recorder and the meters still get the strip.
    /// Fades over 5 ms. A mixer sent with
    /// [`Command::SetInputMixer`](crate::protocol::Command::SetInputMixer) keeps the switch
    /// of each strip id the mixer before it had.
    Monitor(bool),
    /// Wet/dry `0..=1` of the chain slot `slot` ([`InputChainSlot::slot`]), as a track
    /// insert's mix: moves linearly across the next block. A slot without a mix
    /// ([`InputChainSlot::mix`] `None`) leaves it.
    SlotMix {
        /// The project slot index.
        slot: i32,
        /// Wet share.
        amount: f32,
    },
    /// Switches the chain slot `slot` on or off. Off, the slot passes the signal that entered
    /// it, held back by the slot's latency (the chain stays aligned); the switch fades across
    /// the next block.
    SlotEnabled {
        /// The project slot index.
        slot: i32,
        /// On?
        enabled: bool,
    },
}

/// Levels of the input strips, written by the audio thread once per block: the peak in front
/// of the strip and behind it, each falling slowly after a peak.
#[derive(Debug)]
pub struct InputMeters {
    ids: Vec<u32>,
    levels: Vec<[AtomicF32; 2]>,
    /// Chain effects that could not be prepared (switched off in their slots).
    skipped: Vec<SkippedInputSlot>,
}

/// An input chain effect whose `prepare` failed when the mixer was built. Its slot is switched
/// off (it passes its input) and the rest of the mixer runs (see
/// [`InputMeters::skipped_slots`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedInputSlot {
    /// The strip's id.
    pub strip: u32,
    /// The project slot index.
    pub slot: i32,
    /// Why the effect does not run.
    pub reason: String,
}

impl InputMeters {
    /// The chain effects that could not be prepared when this mixer was built: their slots are
    /// switched off. Name them to the user.
    #[must_use]
    pub fn skipped_slots(&self) -> &[SkippedInputSlot] {
        &self.skipped
    }

    /// The strip ids, in strip order.
    #[must_use]
    pub fn ids(&self) -> &[u32] {
        &self.ids
    }

    /// `[input, output]` level of strip `id` (linear peak).
    #[must_use]
    pub fn level(&self, id: u32) -> Option<[f32; 2]> {
        let index = self.ids.iter().position(|i| *i == id)?;
        let pair = self.levels.get(index)?;
        Some([
            pair[0].load(Ordering::Relaxed),
            pair[1].load(Ordering::Relaxed),
        ])
    }
}

/// A gain on its way to a target.
#[derive(Debug, Clone, Copy)]
struct Ramp {
    current: f32,
    target: f32,
}

impl Ramp {
    fn new(value: f32) -> Self {
        Self {
            current: value,
            target: value,
        }
    }

    /// Applies the gain to `samples`, moving at most `step` per sample toward the target.
    fn apply(&mut self, samples: &mut [f32], step: f32) {
        #[allow(clippy::float_cmp, reason = "a settled gain equals its target exactly")]
        if self.current == self.target {
            if self.current != 1.0 {
                for s in samples {
                    *s *= self.current;
                }
            }
            return;
        }
        for s in samples {
            let delta = (self.target - self.current).clamp(-step, step);
            self.current += delta;
            *s *= self.current;
        }
    }
}

/// One effect slot of an input strip's chain.
pub struct InputChainSlot {
    /// The project slot index, which [`InputStripChange::SlotMix`] and
    /// [`InputStripChange::SlotEnabled`] name.
    pub slot: i32,
    /// The effect, not prepared yet (stereo in, stereo out).
    pub processor: Box<dyn Processor>,
    /// Wet/dry `0..=1` of the slot; `None` for a slot that has none (a legacy built-in effect,
    /// whose amount is a parameter of the effect): it runs fully wet.
    pub mix: Option<f32>,
    /// Off, the slot passes its input, held back by its latency.
    pub enabled: bool,
}

impl InputChainSlot {
    /// An enabled, fully wet slot.
    #[must_use]
    pub fn new(slot: i32, processor: Box<dyn Processor>) -> Self {
        Self {
            slot,
            processor,
            mix: Some(1.0),
            enabled: true,
        }
    }
}

impl core::fmt::Debug for InputChainSlot {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("InputChainSlot")
            .field("slot", &self.slot)
            .field("mix", &self.mix)
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

/// The effect chain of one input strip, for [`input_mixer_with_chains`].
pub struct InputChain {
    /// The strip's id.
    pub strip: u32,
    /// The chain's slots in order.
    pub slots: Vec<InputChainSlot>,
    /// Wet share `0..=1` of the chain output against the strip's dry signal.
    pub mix: f32,
    /// Linear gain in front of the chain (`0..=8`).
    pub input_gain: f32,
    /// Linear gain behind the chain, before the mix (`0..=8`).
    pub output_gain: f32,
}

impl core::fmt::Debug for InputChain {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("InputChain")
            .field("strip", &self.strip)
            .field("slots", &self.slots)
            .field("mix", &self.mix)
            .finish_non_exhaustive()
    }
}

fn chain_level(value: f32, max: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, max)
    } else {
        1.0
    }
}

/// A chain slot on the audio thread.
struct SlotRt {
    slot: i32,
    processor: Box<dyn Processor>,
    mix: Option<f32>,
    enabled: bool,
    /// The slot's input, held back by its latency, for its mix and for passing it when off.
    dry: DryMix,
}

impl SlotRt {
    /// The mix the slot heads for: its own (fully wet without one), nothing when off.
    fn target(&self) -> f32 {
        if self.enabled {
            self.mix.map_or(1.0, sanitize_mix)
        } else {
            0.0
        }
    }
}

/// A strip's chain on the audio thread.
struct ChainRt {
    slots: Vec<SlotRt>,
    mix: f32,
    input_gain: f32,
    output_gain: f32,
    wet: AudioBuffer,
    dry: AudioBuffer,
    /// Holds the dry signal back by the chain's latency (`None`: no latency or no dry share).
    dry_delay: Option<crate::mixer::dry_mix::DelayLine>,
    /// Sum of the slots' latencies: how late the chain's output is.
    latency: u32,
    events_out: EventBuffer,
    transport: TransportInfo,
}

impl ChainRt {
    /// Runs the chain over the first `frames` frames of `wet` (the strip's signal).
    fn process(&mut self, frames: usize) {
        self.wet.set_frames(frames);
        self.dry.set_frames(frames);
        if (self.input_gain - 1.0).abs() > 0.001 {
            for ch in 0..2 {
                for s in self.wet.channel_mut(ch) {
                    *s *= self.input_gain;
                }
            }
        }
        let blend = self.mix < 0.999;
        if blend {
            for ch in 0..2 {
                self.dry
                    .channel_mut(ch)
                    .copy_from_slice(self.wet.channel(ch));
            }
            // The chain's output is late by its latency: the dry copy waits as long.
            if let Some(delay) = self.dry_delay.as_mut() {
                delay.process(&mut self.dry, 0, frames);
            }
        }
        for slot in &mut self.slots {
            let target = slot.target();
            let mut main = self.wet.view_mut();
            slot.dry.capture(&main);
            // An off slot still runs the block it fades out in; after that it only passes.
            let mut mix = Some(target);
            if slot.enabled || !slot.dry.is_dry() {
                self.events_out.clear();
                let mut ctx = ProcessContext {
                    frames: u32::try_from(frames).unwrap_or(u32::MAX),
                    main: main.reborrow(),
                    aux_inputs: &[],
                    aux_outputs: &mut [],
                    events_in: &[],
                    events_out: &mut self.events_out,
                    sysex_in: &[],
                    transport: &self.transport,
                };
                if slot.processor.process(&mut ctx) == ProcessStatus::Error {
                    // A failed effect leaves the strip silent for the block.
                    main.clear();
                    mix = None;
                }
            }
            slot.dry.mix(&mut main, mix);
        }
        let (wet_gain, dry_gain) = if blend {
            (self.output_gain * self.mix, 1.0 - self.mix)
        } else {
            (self.output_gain, 0.0)
        };
        for ch in 0..2 {
            let dry = self.dry.channel(ch);
            for (i, s) in self.wet.channel_mut(ch).iter_mut().enumerate() {
                let d = if blend {
                    dry.get(i).copied().unwrap_or(0.0)
                } else {
                    0.0
                };
                *s = if s.is_finite() { *s } else { 0.0 } * wet_gain + d * dry_gain;
            }
        }
    }
}

struct StripRt {
    desc: InputStripDesc,
    left: Ramp,
    right: Ramp,
    /// Held meter values `[input, output]`.
    held: [f32; 2],
    chain: Option<ChainRt>,
    /// What monitoring hears of the strip: 1 (Monitor on) or 0.
    monitor: Ramp,
}

impl StripRt {
    fn targets(desc: &InputStripDesc) -> (f32, f32) {
        let gain = if desc.muted {
            0.0
        } else if desc.gain.is_finite() {
            desc.gain.clamp(0.0, MAX_INPUT_GAIN)
        } else {
            1.0
        };
        let balance = if desc.balance.is_finite() {
            desc.balance.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let stereo = desc.right.is_some();
        let sign = if desc.phase_inverted { -1.0 } else { 1.0 };
        let left = gain
            * if stereo && balance > 0.0 {
                1.0 - balance
            } else {
                1.0
            };
        let right = gain
            * if stereo && balance < 0.0 {
                1.0 + balance
            } else {
                1.0
            };
        (left * sign, right * sign)
    }

    /// The chain slot with project index `slot`.
    fn slot_mut(&mut self, slot: i32) -> Option<&mut SlotRt> {
        self.chain
            .as_mut()?
            .slots
            .iter_mut()
            .find(|s| s.slot == slot)
    }

    fn retarget(&mut self) {
        let (left, right) = Self::targets(&self.desc);
        self.left.target = left;
        self.right.target = right;
    }
}

fn peak(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0f32, |acc, s| acc.max(s.abs()))
}

/// The audio-thread half of the input mixer. Build it with [`input_mixer`].
pub struct InputMixerRt {
    strips: Vec<StripRt>,
    /// The device input after the strips (what monitoring hears).
    processed: AudioBuffer,
    /// What the recorder gets: `processed`, with the raw input on the channels of dry strips,
    /// each channel held back to `record_latency`.
    record: AudioBuffer,
    /// How late every channel of `record` is: the largest strip chain latency.
    record_latency: u32,
    /// Per device channel: the latency of the chain of the strip on it (0 without one).
    port_latency: Vec<u32>,
    /// Per device channel: the delay that brings it to `record_latency` (empty when that is 0).
    pads: Vec<RecordPad>,
    meters: Arc<InputMeters>,
    /// Largest gain change per sample.
    step: f32,
    sample_rate: f64,
}

impl core::fmt::Debug for InputMixerRt {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("InputMixerRt")
            .field("strips", &self.strips.len())
            .field("channels", &self.processed.num_channels())
            .finish_non_exhaustive()
    }
}

/// Builds an input mixer for a device with `channels` input channels, running at `sample_rate`
/// with blocks of up to `max_block_frames`. At most [`MAX_INPUT_STRIPS`] strips are kept; a
/// strip on a channel the device does not have does nothing. Allocates: call off the audio
/// thread.
#[must_use]
pub fn input_mixer(
    strips: &[InputStripDesc],
    channels: usize,
    sample_rate: f64,
    max_block_frames: usize,
) -> (Box<InputMixerRt>, Arc<InputMeters>) {
    build(
        strips,
        Vec::new(),
        Vec::new(),
        channels,
        sample_rate,
        max_block_frames,
    )
}

/// [`input_mixer`] with effect chains on some strips. The processors are prepared here (call
/// on the thread that may prepare them: the plug-in main thread for hosted plug-ins) and
/// released when the mixer is dropped. A chain for a strip that is not there is dropped.
///
/// An effect whose `prepare` fails is switched off in its slot (it passes its input) and
/// listed in [`InputMeters::skipped_slots`]; the strip and the rest of the mixer run.
///
/// # Errors
/// None any more: the `Result` stays for callers that match on it.
pub fn input_mixer_with_chains(
    strips: &[InputStripDesc],
    mut chains: Vec<InputChain>,
    channels: usize,
    sample_rate: f64,
    max_block_frames: usize,
) -> Result<(Box<InputMixerRt>, Arc<InputMeters>), ProcessorError> {
    let rate = if sample_rate.is_finite() && sample_rate > 0.0 {
        sample_rate
    } else {
        48_000.0
    };
    let info = PrepareInfo {
        sample_rate: rate,
        max_block_frames: u32::try_from(max_block_frames.max(1)).unwrap_or(u32::MAX),
        mode: ProcessMode::Realtime,
        layout: BusLayout::stereo_effect(),
    };
    let mut skipped = Vec::new();
    for chain in &mut chains {
        for slot in &mut chain.slots {
            if let Err(error) = slot.processor.prepare(&info) {
                // The effect cannot run: its slot passes the input, the strip plays.
                let mut inert: Box<dyn Processor> = Box::new(crate::plan::Inert);
                // The stand-in accepts every configuration.
                let _ = inert.prepare(&info);
                slot.processor = inert;
                slot.enabled = false;
                skipped.push(SkippedInputSlot {
                    strip: chain.strip,
                    slot: slot.slot,
                    reason: error.to_string(),
                });
            }
        }
    }
    Ok(build(
        strips,
        chains,
        skipped,
        channels,
        sample_rate,
        max_block_frames,
    ))
}

fn build(
    strips: &[InputStripDesc],
    mut chains: Vec<InputChain>,
    skipped: Vec<SkippedInputSlot>,
    channels: usize,
    sample_rate: f64,
    max_block_frames: usize,
) -> (Box<InputMixerRt>, Arc<InputMeters>) {
    let strips = strips.get(..MAX_INPUT_STRIPS).unwrap_or(strips);
    let meters = Arc::new(InputMeters {
        ids: strips.iter().map(|s| s.id).collect(),
        levels: strips
            .iter()
            .map(|_| [AtomicF32::new(0.0), AtomicF32::new(0.0)])
            .collect(),
        skipped,
    });
    let sample_rate = if sample_rate.is_finite() && sample_rate > 0.0 {
        sample_rate
    } else {
        48_000.0
    };
    #[allow(clippy::cast_possible_truncation, reason = "a small positive ratio")]
    let step = (f64::from(MAX_INPUT_GAIN) / (GAIN_RAMP_SECONDS * sample_rate)) as f32;
    let mut mixer = InputMixerRt {
        strips: strips
            .iter()
            .map(|desc| {
                let (left, right) = StripRt::targets(desc);
                let chain = chains
                    .iter()
                    .position(|c| c.strip == desc.id && !c.slots.is_empty())
                    .map(|index| chains.swap_remove(index))
                    .map(|chain| {
                        let mix = chain_level(chain.mix, 1.0);
                        // Every slot counts: an off one passes its input as late as it would
                        // its output.
                        let latency = chain.slots.iter().fold(0u32, |sum, s| {
                            sum.saturating_add(bounded_latency(s.processor.latency_frames()))
                        });
                        let block = max_block_frames.max(1);
                        let slots = chain
                            .slots
                            .into_iter()
                            .map(|slot| {
                                let delay = usize::try_from(bounded_latency(
                                    slot.processor.latency_frames(),
                                ))
                                .unwrap_or(0);
                                SlotRt {
                                    slot: slot.slot,
                                    processor: slot.processor,
                                    mix: slot.mix,
                                    enabled: slot.enabled,
                                    dry: DryMix::new(2, block, delay),
                                }
                            })
                            .collect();
                        ChainRt {
                            dry_delay: (mix < 0.999 && latency > 0).then(|| {
                                crate::mixer::dry_mix::DelayLine::new(
                                    2,
                                    usize::try_from(latency).unwrap_or(0),
                                )
                            }),
                            slots,
                            latency,
                            mix,
                            input_gain: chain_level(chain.input_gain, 8.0),
                            output_gain: chain_level(chain.output_gain, 8.0),
                            wet: AudioBuffer::new(2, max_block_frames.max(1)),
                            dry: AudioBuffer::new(2, max_block_frames.max(1)),
                            events_out: EventBuffer::with_capacity(64),
                            transport: TransportInfo::default(),
                        }
                    });
                StripRt {
                    desc: *desc,
                    left: Ramp::new(left),
                    right: Ramp::new(right),
                    held: [0.0; 2],
                    chain,
                    monitor: Ramp::new(1.0),
                }
            })
            .collect(),
        processed: AudioBuffer::new(channels, max_block_frames.max(1)),
        record: AudioBuffer::new(channels, max_block_frames.max(1)),
        record_latency: 0,
        port_latency: vec![0; channels],
        pads: Vec::new(),
        meters: Arc::clone(&meters),
        step,
        sample_rate,
    };
    for strip in &mixer.strips {
        let latency = strip.chain.as_ref().map_or(0, |c| c.latency);
        let ports = [Some(strip.desc.left), strip.desc.right];
        for port in ports.into_iter().flatten().map(usize::from) {
            if let Some(slot) = mixer.port_latency.get_mut(port) {
                *slot = (*slot).max(latency);
            }
        }
        mixer.record_latency = mixer.record_latency.max(latency);
    }
    if mixer.record_latency > 0 {
        let longest = usize::try_from(mixer.record_latency).unwrap_or(0);
        mixer.pads = (0..channels).map(|_| RecordPad::new(longest)).collect();
    }
    // Chains of strips that are not there: released here, never run.
    for chain in &mut chains {
        for slot in &mut chain.slots {
            slot.processor.release();
        }
    }
    (Box::new(mixer), meters)
}

impl Drop for InputMixerRt {
    fn drop(&mut self) {
        // The mixer is dropped off the audio thread (it returns as garbage).
        for chain in self.strips.iter_mut().filter_map(|s| s.chain.as_mut()) {
            for slot in &mut chain.slots {
                slot.processor.release();
            }
        }
    }
}

impl InputMixerRt {
    /// Applies a live change to strip `strip`; `false` when there is no such strip (or, for a
    /// slot change, no such slot). Real-time safe.
    pub(crate) fn apply(&mut self, strip: u32, change: InputStripChange) -> bool {
        let Some(target) = self.strips.iter_mut().find(|s| s.desc.id == strip) else {
            return false;
        };
        match change {
            InputStripChange::SlotMix { slot, amount } => {
                return target.slot_mut(slot).is_some_and(|s| {
                    if s.mix.is_some() {
                        s.mix = Some(amount);
                    }
                    true
                });
            }
            InputStripChange::SlotEnabled { slot, enabled } => {
                return target.slot_mut(slot).is_some_and(|s| {
                    s.enabled = enabled;
                    true
                });
            }
            InputStripChange::Gain(gain) => target.desc.gain = gain,
            InputStripChange::Balance(balance) => target.desc.balance = balance,
            InputStripChange::Mute(muted) => target.desc.muted = muted,
            InputStripChange::PhaseInvert(inverted) => target.desc.phase_inverted = inverted,
            InputStripChange::RecordDry(dry) => target.desc.record_dry = dry,
            InputStripChange::Monitor(on) => {
                target.monitor.target = if on { 1.0 } else { 0.0 };
            }
        }
        target.retarget();
        true
    }

    /// Takes the Monitor switch of every strip of `old` with the same id (settled: a strip
    /// that was off starts silent). Real-time safe.
    pub(crate) fn adopt_monitors(&mut self, old: &Self) {
        for strip in &mut self.strips {
            if let Some(before) = old.strips.iter().find(|s| s.desc.id == strip.desc.id) {
                strip.monitor = Ramp::new(before.monitor.target);
            }
        }
    }

    /// Runs the strips over one block of device input. Afterwards [`monitor`](Self::monitor)
    /// and [`record`](Self::record) hold the block. Real-time safe.
    pub(crate) fn process(&mut self, input: &AudioView<'_>) {
        let frames = input.frames().min(self.processed.capacity());
        self.processed.set_frames(frames);
        self.record.set_frames(frames);
        let channels = self.processed.num_channels();
        for ch in 0..channels {
            match input.get_channel(ch).and_then(|c| c.get(..frames)) {
                Some(source) => self.processed.channel_mut(ch).copy_from_slice(source),
                None => self.processed.channel_mut(ch).fill(0.0),
            }
        }
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_precision_loss,
            reason = "block lengths; the release factor is a display value"
        )]
        let release =
            0.1f64.powf(frames as f64 / (METER_RELEASE_SECONDS * self.sample_rate)) as f32;
        let step = self.step;
        let mut any_dry = false;
        for (index, strip) in self.strips.iter_mut().enumerate() {
            let left = usize::from(strip.desc.left);
            let right = strip.desc.right.map(usize::from).filter(|r| *r != left);
            if left >= channels {
                continue;
            }
            let mut peaks = [0.0f32; 2];
            peaks[0] = peak(self.processed.channel(left));
            let right_port = right.filter(|r| *r < channels);
            if let Some(port) = right_port {
                peaks[0] = peaks[0].max(peak(self.processed.channel(port)));
            }
            // The strip's effect chain, in front of its gain.
            if let Some(chain) = strip.chain.as_mut() {
                let n = frames.min(chain.wet.capacity());
                chain.wet.set_frames(n);
                for (side, port) in [left, right_port.unwrap_or(left)].into_iter().enumerate() {
                    if let Some(source) = self.processed.channel(port).get(..n) {
                        chain.wet.channel_mut(side).copy_from_slice(source);
                    }
                }
                chain.process(n);
                // A mono strip takes the left side back.
                for (side, port) in [Some(left), right_port].into_iter().enumerate() {
                    let Some(port) = port else {
                        continue;
                    };
                    if let Some(target) = self.processed.channel_mut(port).get_mut(..n) {
                        target.copy_from_slice(chain.wet.channel(side));
                    }
                }
            }
            strip.left.apply(self.processed.channel_mut(left), step);
            peaks[1] = peak(self.processed.channel(left));
            if let Some(right) = right_port {
                strip.right.apply(self.processed.channel_mut(right), step);
                peaks[1] = peaks[1].max(peak(self.processed.channel(right)));
            } else {
                // A mono strip keeps its unused side settled.
                strip.right.current = strip.right.target;
            }
            for (held, value) in strip.held.iter_mut().zip(peaks) {
                *held = value.max(*held * release);
            }
            if let Some(pair) = self.meters.levels.get(index) {
                pair[0].store(strip.held[0], Ordering::Relaxed);
                pair[1].store(strip.held[1], Ordering::Relaxed);
            }
            any_dry |= strip.desc.record_dry;
        }
        // The recorder's block: the processed one, raw on the channels of dry strips.
        for ch in 0..channels {
            let dry = any_dry
                && self.strips.iter().any(|s| {
                    s.desc.record_dry
                        && (usize::from(s.desc.left) == ch
                            || s.desc.right.is_some_and(|r| usize::from(r) == ch))
                });
            let raw = input.get_channel(ch).and_then(|c| c.get(..frames));
            let late = match (dry, raw) {
                (true, Some(source)) => {
                    self.record.channel_mut(ch).copy_from_slice(source);
                    0
                }
                _ => {
                    let (record, processed) = (&mut self.record, &self.processed);
                    record
                        .channel_mut(ch)
                        .copy_from_slice(processed.channel(ch));
                    self.port_latency.get(ch).copied().unwrap_or(0)
                }
            };
            if let Some(pad) = self.pads.get_mut(ch) {
                let delay = usize::try_from(self.record_latency.saturating_sub(late)).unwrap_or(0);
                pad.process(self.record.channel_mut(ch), delay);
            }
        }
        // Monitor switched off: the monitoring block loses the strip, the recorder keeps it.
        // The fade is as long as a unity gain change.
        let fade = step / MAX_INPUT_GAIN;
        for strip in &mut self.strips {
            let left = usize::from(strip.desc.left);
            if left >= channels {
                continue;
            }
            let mut ramp = strip.monitor;
            if let Some(right) = strip
                .desc
                .right
                .map(usize::from)
                .filter(|r| *r != left && *r < channels)
            {
                let mut side = strip.monitor;
                side.apply(self.processed.channel_mut(right), fade);
            }
            ramp.apply(self.processed.channel_mut(left), fade);
            strip.monitor = ramp;
        }
    }

    /// The processed block (monitoring).
    pub(crate) fn monitor(&self) -> AudioView<'_> {
        self.processed.view()
    }

    /// The block the recorder captures.
    pub(crate) fn record(&self) -> AudioView<'_> {
        self.record.view()
    }

    /// Frames every channel of the recorder's block is late by: the largest strip chain
    /// latency (0 without chains). Fixed for the mixer's life.
    #[must_use]
    pub fn record_latency(&self) -> u32 {
        self.record_latency
    }
}

/// A delay of `0..=longest` frames for one channel, changeable between blocks (a strip that
/// starts recording dry needs a longer one).
struct RecordPad {
    ring: Vec<f32>,
    write: usize,
}

impl RecordPad {
    /// Allocates.
    fn new(longest: usize) -> Self {
        Self {
            ring: vec![0.0; longest + 1],
            write: 0,
        }
    }

    /// Delays `samples` in place by `delay` frames (at most `longest`). Real-time safe.
    fn process(&mut self, samples: &mut [f32], delay: usize) {
        let size = self.ring.len();
        let delay = delay.min(size - 1);
        for s in samples {
            self.ring[self.write] = *s;
            *s = self.ring[(self.write + size - delay) % size];
            self.write = (self.write + 1) % size;
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::float_cmp, reason = "tests")]

    use super::*;

    fn input(values: [f32; 3], frames: usize) -> AudioBuffer {
        let mut buffer = AudioBuffer::new(3, frames);
        buffer.set_frames(frames);
        for (ch, value) in values.into_iter().enumerate() {
            buffer.channel_mut(ch).fill(value);
        }
        buffer
    }

    #[test]
    fn strips_shape_their_channels_and_leave_the_rest() {
        let strips = [
            InputStripDesc {
                gain: 2.0,
                balance: 0.5,
                ..InputStripDesc::stereo(1, 0, 1)
            },
            InputStripDesc {
                phase_inverted: true,
                record_dry: true,
                ..InputStripDesc::mono(2, 2)
            },
        ];
        let (mut mixer, meters) = input_mixer(&strips, 3, 48_000.0, 64);
        let raw = input([0.1, 0.2, 0.3], 64);
        mixer.process(&raw.view());
        let out = mixer.monitor();
        // Balance to the right cuts the left side: 0.1 * 2 * 0.5, right 0.2 * 2.
        assert!((out.channel(0)[0] - 0.1).abs() < 1e-6);
        assert!((out.channel(1)[0] - 0.4).abs() < 1e-6);
        assert!((out.channel(2)[0] + 0.3).abs() < 1e-6);
        // The dry strip records the raw input; the other one records what is heard.
        let record = mixer.record();
        assert_eq!(record.channel(2)[0], 0.3);
        assert!((record.channel(1)[0] - 0.4).abs() < 1e-6);
        // Meters: the larger side in front of the strip and behind it.
        assert_eq!(meters.ids(), &[1, 2]);
        let level = meters.level(1).unwrap();
        assert!((level[0] - 0.2).abs() < 1e-6 && (level[1] - 0.4).abs() < 1e-6);
        assert!(meters.level(7).is_none());
    }

    #[test]
    fn changes_ramp_and_mute_silences() {
        let (mut mixer, meters) = input_mixer(&[InputStripDesc::mono(1, 0)], 3, 48_000.0, 512);
        let raw = input([0.5, 0.0, 0.0], 512);
        assert!(mixer.apply(1, InputStripChange::Mute(true)));
        assert!(!mixer.apply(9, InputStripChange::Mute(true)));
        mixer.process(&raw.view());
        let out = mixer.monitor();
        // The gain falls over 5 ms (240 frames at 48 kHz from unity), without a step.
        assert!(out.channel(0)[0] > 0.49);
        assert!(out.channel(0)[30] > 0.0 && out.channel(0)[30] < out.channel(0)[0]);
        assert_eq!(out.channel(0)[511], 0.0);
        // The input meter still shows the signal; the output meter falls after the block.
        assert_eq!(meters.level(1).unwrap()[0], 0.5);
        mixer.process(&raw.view());
        assert_eq!(mixer.monitor().channel(0)[0], 0.0);
        assert!(mixer.apply(1, InputStripChange::Mute(false)));
        assert!(mixer.apply(1, InputStripChange::Gain(9.0)));
        mixer.process(&raw.view());
        // The gain is limited to 4.
        assert!((mixer.monitor().channel(0)[511] - 2.0).abs() < 1e-6);
    }

    #[test]
    fn monitor_off_silences_monitoring_and_keeps_the_recording() {
        let strips = [InputStripDesc::stereo(1, 0, 1), InputStripDesc::mono(2, 2)];
        let (mut mixer, meters) = input_mixer(&strips, 3, 48_000.0, 512);
        let raw = input([0.5, 0.25, 0.3], 512);
        assert!(mixer.apply(1, InputStripChange::Monitor(false)));
        mixer.process(&raw.view());
        let out = mixer.monitor();
        // A fade of 5 ms (240 frames at 48 kHz), both sides alike.
        assert!(out.channel(0)[0] > 0.49);
        assert_eq!(out.channel(1)[100] * 2.0, out.channel(0)[100]);
        assert!(out.channel(0)[100] > 0.0 && out.channel(0)[100] < 0.5);
        assert_eq!(out.channel(0)[300], 0.0);
        assert_eq!(out.channel(1)[511], 0.0);
        // The other strip is heard.
        assert_eq!(out.channel(2)[511], 0.3);
        // The recorder and the meters still get the strip.
        let record = mixer.record();
        assert_eq!(record.channel(0)[511], 0.5);
        assert_eq!(record.channel(1)[511], 0.25);
        assert_eq!(meters.level(1).unwrap()[1], 0.5);
        mixer.process(&raw.view());
        assert_eq!(mixer.monitor().channel(0)[0], 0.0);

        // A mixer built again keeps the switch of the same strip id, settled.
        let (mut rebuilt, _) = input_mixer(&strips, 3, 48_000.0, 512);
        rebuilt.adopt_monitors(&mixer);
        rebuilt.process(&raw.view());
        assert_eq!(rebuilt.monitor().channel(0)[0], 0.0);
        assert_eq!(rebuilt.monitor().channel(2)[0], 0.3);
        assert!(rebuilt.apply(1, InputStripChange::Monitor(true)));
        rebuilt.process(&raw.view());
        assert_eq!(rebuilt.monitor().channel(0)[511], 0.5);
    }

    /// Adds a constant to both sides; fails to prepare on request.
    struct Lift(f32, bool);

    impl Processor for Lift {
        fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
            if self.1 {
                Err(ProcessorError::UnsupportedLayout)
            } else {
                Ok(())
            }
        }

        fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
            for ch in 0..ctx.main.num_channels() {
                for s in ctx.main.channel_mut(ch) {
                    *s += self.0;
                }
            }
            ProcessStatus::Continue
        }
    }

    #[test]
    fn a_strip_chain_runs_in_front_of_the_gain() {
        let strips = [
            InputStripDesc {
                gain: 2.0,
                ..InputStripDesc::mono(1, 0)
            },
            InputStripDesc::stereo(2, 1, 2),
        ];
        let chains = vec![
            InputChain {
                strip: 1,
                slots: vec![InputChainSlot::new(0, Box::new(Lift(0.1, false)))],
                mix: 1.0,
                input_gain: 1.0,
                output_gain: 0.5,
            },
            InputChain {
                strip: 2,
                slots: vec![InputChainSlot::new(0, Box::new(Lift(1.0, false)))],
                mix: 0.25,
                input_gain: 1.0,
                output_gain: 1.0,
            },
            // A chain for a strip that is not there is dropped.
            InputChain {
                strip: 9,
                slots: vec![InputChainSlot::new(0, Box::new(Lift(5.0, false)))],
                mix: 1.0,
                input_gain: 1.0,
                output_gain: 1.0,
            },
        ];
        let (mut mixer, meters) =
            input_mixer_with_chains(&strips, chains, 3, 48_000.0, 64).unwrap();
        let raw = input([0.3, 0.2, 0.4], 64);
        mixer.process(&raw.view());
        let out = mixer.monitor();
        // Mono strip: (0.3 + 0.1) * 0.5 through the chain, then the strip gain of 2.
        assert!((out.channel(0)[0] - 0.4).abs() < 1e-6);
        // Stereo strip at a quarter wet: dry * 0.75 + (dry + 1) * 0.25.
        assert!((out.channel(1)[0] - 0.45).abs() < 1e-6);
        assert!((out.channel(2)[0] - 0.65).abs() < 1e-6);
        // The input meter shows the signal in front of the chain.
        assert!((meters.level(1).unwrap()[0] - 0.3).abs() < 1e-6);
        assert!((meters.level(1).unwrap()[1] - 0.4).abs() < 1e-6);

        assert!(meters.skipped_slots().is_empty());
    }

    /// An input effect that cannot be prepared is switched off in its slot and named; its
    /// strip passes the signal through the rest of the chain, and the other strips run.
    #[test]
    fn an_input_effect_that_fails_to_prepare_is_switched_off() {
        let strips = [
            InputStripDesc {
                gain: 2.0,
                ..InputStripDesc::mono(1, 0)
            },
            InputStripDesc::stereo(2, 1, 2),
        ];
        let chains = vec![
            InputChain {
                strip: 1,
                slots: vec![
                    InputChainSlot::new(4, Box::new(Lift(9.0, true))),
                    InputChainSlot::new(6, Box::new(Lift(0.1, false))),
                ],
                mix: 1.0,
                input_gain: 1.0,
                output_gain: 1.0,
            },
            InputChain {
                strip: 2,
                slots: vec![InputChainSlot::new(0, Box::new(Lift(1.0, false)))],
                mix: 1.0,
                input_gain: 1.0,
                output_gain: 1.0,
            },
        ];
        let (mut mixer, meters) =
            input_mixer_with_chains(&strips, chains, 3, 48_000.0, 64).unwrap();
        let skipped = meters.skipped_slots();
        assert_eq!(skipped.len(), 1, "{skipped:?}");
        assert_eq!((skipped[0].strip, skipped[0].slot), (1, 4));
        assert!(!skipped[0].reason.is_empty());
        let raw = input([0.3, 0.2, 0.4], 64);
        mixer.process(&raw.view());
        let out = mixer.monitor();
        // Strip 1: the failed slot passes, the next one adds 0.1, then the gain of 2.
        assert!(
            (out.channel(0)[0] - 0.8).abs() < 1e-6,
            "{}",
            out.channel(0)[0]
        );
        // Strip 2 runs its own chain.
        assert!(
            (out.channel(1)[0] - 1.2).abs() < 1e-6,
            "{}",
            out.channel(1)[0]
        );
        assert!(
            (out.channel(2)[0] - 1.4).abs() < 1e-6,
            "{}",
            out.channel(2)[0]
        );
    }

    #[test]
    fn slot_mix_and_power_change_the_running_chain() {
        let slots = vec![
            InputChainSlot {
                mix: Some(0.5),
                ..InputChainSlot::new(3, Box::new(Lift(0.1, false)))
            },
            InputChainSlot {
                enabled: false,
                ..InputChainSlot::new(5, Box::new(Lift(1.0, false)))
            },
            // A built-in effect: its amount is no mix.
            InputChainSlot {
                mix: None,
                ..InputChainSlot::new(7, Box::new(Lift(2.0, false)))
            },
        ];
        let chains = vec![InputChain {
            strip: 1,
            slots,
            mix: 1.0,
            input_gain: 1.0,
            output_gain: 1.0,
        }];
        let strips = [InputStripDesc::mono(1, 0)];
        let (mut mixer, _) = input_mixer_with_chains(&strips, chains, 3, 48_000.0, 64).unwrap();
        let raw = input([0.3, 0.0, 0.0], 64);
        let run = |mixer: &mut InputMixerRt| {
            mixer.process(&raw.view());
            let out = mixer.monitor().channel(0).to_vec();
            (out[0], out[63])
        };
        // Half of (0.3 + 0.1), the off slot passes, the built-in one adds 2.
        let (first, _) = run(&mut mixer);
        assert!((first - 2.35).abs() < 1e-6, "{first}");

        // The mix moves across one block, then holds.
        assert!(mixer.apply(
            1,
            InputStripChange::SlotMix {
                slot: 3,
                amount: 1.0
            }
        ));
        let (start, end) = run(&mut mixer);
        assert!(start > 2.35 && start < 2.4, "{start}");
        assert!((end - 2.4).abs() < 1e-6, "{end}");
        // A slot without a mix keeps running fully wet.
        assert!(mixer.apply(
            1,
            InputStripChange::SlotMix {
                slot: 7,
                amount: 0.0
            }
        ));
        assert!((run(&mut mixer).0 - 2.4).abs() < 1e-6);

        // Switched on, the slot fades in over a block; off, it fades out and passes again.
        assert!(mixer.apply(
            1,
            InputStripChange::SlotEnabled {
                slot: 5,
                enabled: true
            }
        ));
        let (start, end) = run(&mut mixer);
        assert!(start < 2.5, "{start}");
        assert!((end - 3.4).abs() < 1e-6, "{end}");
        assert!((run(&mut mixer).0 - 3.4).abs() < 1e-6);
        assert!(mixer.apply(
            1,
            InputStripChange::SlotEnabled {
                slot: 5,
                enabled: false
            }
        ));
        let (start, end) = run(&mut mixer);
        assert!(start > 3.3, "{start}");
        assert!((end - 2.4).abs() < 1e-6, "{end}");
        assert!((run(&mut mixer).0 - 2.4).abs() < 1e-6);

        // No such slot, no such strip.
        assert!(!mixer.apply(
            1,
            InputStripChange::SlotEnabled {
                slot: 9,
                enabled: true
            }
        ));
        assert!(!mixer.apply(
            2,
            InputStripChange::SlotMix {
                slot: 3,
                amount: 0.0
            }
        ));
    }
}

#[cfg(test)]
mod dry_delay_tests {
    use super::*;

    /// Delays by `latency` frames (reported) and doubles the signal.
    struct LatentGain {
        latency: usize,
        ring: Vec<[f32; 2]>,
        write: usize,
    }

    impl Processor for LatentGain {
        fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
            self.ring = vec![[0.0; 2]; self.latency];
            Ok(())
        }

        fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
            for i in 0..ctx.main.frames() {
                for ch in 0..ctx.main.num_channels().min(2) {
                    let sample = &mut ctx.main.channel_mut(ch)[i];
                    *sample = core::mem::replace(&mut self.ring[self.write][ch], *sample * 2.0);
                }
                self.write = (self.write + 1) % self.ring.len();
            }
            ProcessStatus::Continue
        }

        fn latency_frames(&self) -> u32 {
            u32::try_from(self.latency).unwrap_or(u32::MAX)
        }
    }

    fn latent_chain(strip: u32, latency: usize) -> InputChain {
        InputChain {
            strip,
            slots: vec![InputChainSlot::new(
                0,
                Box::new(LatentGain {
                    latency,
                    ring: Vec::new(),
                    write: 0,
                }),
            )],
            mix: 1.0,
            input_gain: 1.0,
            output_gain: 1.0,
        }
    }

    /// The frame of the first non-zero sample of each channel of the recorder's block over
    /// three blocks, for a click at frame 5 on every input.
    fn recorded_clicks(mixer: &mut InputMixerRt, channels: usize) -> Vec<Option<usize>> {
        const BLOCK: usize = 64;
        let mut first = vec![None; channels];
        for block in 0..3 {
            let mut raw = AudioBuffer::new(channels, BLOCK);
            raw.clear();
            if block == 0 {
                for ch in 0..channels {
                    raw.channel_mut(ch)[5] = 1.0;
                }
            }
            mixer.process(&raw.view());
            for (ch, found) in first.iter_mut().enumerate() {
                if found.is_none() {
                    let at = mixer.record().channel(ch).iter().position(|s| *s != 0.0);
                    *found = at.map(|i| block * BLOCK + i);
                }
            }
        }
        first
    }

    /// Every recorded channel is as late as the latest strip
    /// chain, a dry strip included, and the mixer reports that delay.
    #[test]
    fn recorded_channels_are_held_back_to_the_latest_strip_chain() {
        let strips = [
            InputStripDesc::mono(1, 0),
            InputStripDesc::mono(2, 1),
            InputStripDesc::mono(3, 2),
        ];
        let chains = vec![latent_chain(1, 40), latent_chain(2, 12)];
        let Ok((mut mixer, _)) = input_mixer_with_chains(&strips, chains, 3, 48_000.0, 64) else {
            panic!("the mixer was not built");
        };
        assert_eq!(mixer.record_latency(), 40);
        assert_eq!(
            recorded_clicks(&mut mixer, 3),
            vec![Some(45), Some(45), Some(45)]
        );
        // Recording dry, strip 1's channel skips its chain and waits the whole 40 frames.
        assert!(mixer.apply(1, InputStripChange::RecordDry(true)));
        assert_eq!(
            recorded_clicks(&mut mixer, 3),
            vec![Some(45), Some(45), Some(45)]
        );
        // Monitoring is not held back: the chainless strip is heard at once.
        let mut raw = AudioBuffer::new(3, 64);
        raw.clear();
        raw.channel_mut(2)[5] = 1.0;
        mixer.process(&raw.view());
        assert!((mixer.monitor().channel(2)[5] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn a_mixer_without_chains_records_without_delay() {
        let Ok((mut mixer, _)) =
            input_mixer_with_chains(&[InputStripDesc::mono(1, 0)], Vec::new(), 1, 48_000.0, 64)
        else {
            panic!("the mixer was not built");
        };
        assert_eq!(mixer.record_latency(), 0);
        assert_eq!(recorded_clicks(&mut mixer, 1), vec![Some(5)]);
    }

    /// 1.x: the chain-level dry signal is delayed by the chain latency.
    #[test]
    fn a_latent_strip_chain_at_half_mix_gives_one_peak() {
        const LATENCY: usize = 40;
        const BLOCK: usize = 64;
        let chains = vec![InputChain {
            strip: 1,
            slots: vec![InputChainSlot::new(
                0,
                Box::new(LatentGain {
                    latency: LATENCY,
                    ring: Vec::new(),
                    write: 0,
                }),
            )],
            mix: 0.5,
            input_gain: 1.0,
            output_gain: 1.0,
        }];
        let built =
            input_mixer_with_chains(&[InputStripDesc::mono(1, 0)], chains, 1, 48_000.0, BLOCK);
        let Ok((mut mixer, _meters)) = built else {
            panic!("the mixer was not built");
        };
        let mut heard = Vec::new();
        for block in 0..3 {
            let mut raw = AudioBuffer::new(1, BLOCK);
            raw.clear();
            if block == 0 {
                raw.channel_mut(0)[5] = 1.0;
            }
            mixer.process(&raw.view());
            heard.extend_from_slice(mixer.monitor().channel(0));
        }
        // Wet (2.0) and dry (1.0) both arrive at frame 5 + 40: 2 * 0.5 + 1 * 0.5.
        for (i, s) in heard.iter().enumerate() {
            let expected = if i == 5 + LATENCY { 1.5 } else { 0.0 };
            assert!((s - expected).abs() < 1e-6, "frame {i}: {s}");
        }
    }

    /// The 1.x processing and dry-take checks on a
    /// six-port bank: a stereo strip with an insert on ports 1-2 (legacy channel
    /// 0), mono strips on ports 3 and 4, nothing on ports 5 and 6.
    #[test]
    #[allow(
        clippy::cast_precision_loss,
        clippy::needless_range_loop,
        reason = "test ramp; ports by index"
    )]
    fn a_strip_bank_changes_only_its_own_ports_and_records_wet_or_dry() {
        const FRAMES: usize = 128;
        let strips = [
            InputStripDesc::stereo(0, 0, 1),
            InputStripDesc::mono(1, 2),
            InputStripDesc::mono(2, 3),
        ];
        /// Adds 0.07 to both sides.
        struct Add;
        impl Processor for Add {
            fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
                Ok(())
            }
            fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
                for ch in 0..ctx.main.num_channels() {
                    for s in ctx.main.channel_mut(ch) {
                        *s += 0.07;
                    }
                }
                ProcessStatus::Continue
            }
        }
        let chain = || {
            vec![InputChain {
                strip: 0,
                slots: vec![InputChainSlot::new(0, Box::new(Add))],
                mix: 1.0,
                input_gain: 1.0,
                output_gain: 1.0,
            }]
        };
        let (mut mixer, meters) =
            input_mixer_with_chains(&strips, chain(), 6, 48_000.0, FRAMES).unwrap();
        // The legacy ramp: 0.05 * (port + 1) + 0.0001 * frame.
        let mut raw = AudioBuffer::new(6, FRAMES);
        raw.set_frames(FRAMES);
        for ch in 0..6 {
            for (i, s) in raw.channel_mut(ch).iter_mut().enumerate() {
                *s = 0.05 * (ch + 1) as f32 + 0.0001 * i as f32;
            }
        }
        let block = |mixer: &mut InputMixerRt| {
            mixer.process(&raw.view());
            let out = mixer.monitor();
            (0..6)
                .map(|ch| out.channel(ch).to_vec())
                .collect::<Vec<_>>()
        };

        // Neutral strips and ports without a strip pass bit-exactly beside the insert.
        let out = block(&mut mixer);
        for ch in 2..6 {
            assert_eq!(out[ch], raw.channel(ch), "port {}", ch + 1);
        }
        assert!((out[0][100] - (raw.channel(0)[100] + 0.07)).abs() < 1e-6);
        // A neutral strip still meters its input.
        assert!(meters.level(1).unwrap()[0] > 0.0);

        // A strip's gain changes only its own port (after the 5 ms ramp).
        assert!(mixer.apply(1, InputStripChange::Gain(0.5)));
        for _ in 0..4 {
            block(&mut mixer);
        }
        let out = block(&mut mixer);
        assert!((out[2][100] - raw.channel(2)[100] * 0.5).abs() < 2e-6);
        assert_eq!(out[3], raw.channel(3));

        // Muting a strip silences only its own port.
        assert!(mixer.apply(2, InputStripChange::Mute(true)));
        for _ in 0..4 {
            block(&mut mixer);
        }
        let out = block(&mut mixer);
        assert!(out[3].iter().all(|s| *s == 0.0));
        assert!(out[4].iter().any(|s| *s != 0.0) && out[0].iter().any(|s| *s != 0.0));

        // The take holds the insert by default and the raw input when the strip records dry;
        // monitoring hears the insert both ways.
        let rec = mixer.record();
        assert!((rec.channel(0)[100] - (raw.channel(0)[100] + 0.07)).abs() < 1e-6);
        assert!((rec.channel(1)[100] - (raw.channel(1)[100] + 0.07)).abs() < 1e-6);
        assert!(mixer.apply(0, InputStripChange::RecordDry(true)));
        let out = block(&mut mixer);
        let rec = mixer.record();
        assert_eq!(rec.channel(0), raw.channel(0));
        assert_eq!(rec.channel(1), raw.channel(1));
        assert!((out[0][100] - (raw.channel(0)[100] + 0.07)).abs() < 1e-6);
        assert!((out[1][100] - (raw.channel(1)[100] + 0.07)).abs() < 1e-6);
    }
}
