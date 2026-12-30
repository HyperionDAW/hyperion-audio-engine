//! Insert chains of pattern mixer channels: the plan's side of
//! [`ChannelInserts`](crate::pattern::ChannelInserts).
//!
//! A chain belongs to one channel of one pattern as it plays on one track. Its processors are
//! created and prepared when the session is compiled, move to the next plan like every insert,
//! and run over the channel's summed audio a whole chunk at a time: input gain, the slots in
//! order, output gain, the mix against the dry signal. A chain keeps being processed while it has a
//! tail: until its
//! output has been silent for [`TAIL_SECONDS`] after the last input.
//!
//! A channel can also carry the Advanced Mixer's console stages ([`PatternConsoleHost`]):
//! the input stage runs in front of the chain, EQ and dynamics behind it.

use hyperion_core::{AudioBuffer, AudioView, AudioViewMut, EventBuffer, TransportInfo};

use super::cross::ChannelTap;
use super::process::{ChainAutomation, run_chain};
use super::{ClipChainRt, MeterBank};
use crate::console::ConsoleRt;
#[cfg(test)]
use crate::mixer::dry_mix::DelayLine;
use crate::pattern::{ChannelInserts, KeySources, KeyTap};
use crate::volume_gate::{GateTime, VolumeGateRt};

/// The sidechain key of one slot of a pattern chain, or of a channel's console compressor: the
/// average of its source channels' outputs for the block and of what keys it from outside the
/// pattern. The buffer
/// is made when the session is compiled.
pub(crate) struct PatternKey {
    /// Source channels, `1..MIXER_CHANNELS`, the slot's own channel left out.
    sources: Box<[u8]>,
    /// The auxiliary input that brings the sources outside the pattern, summed, and how many
    /// they are: each counts, also a silent one.
    external: Option<(usize, u32)>,
    /// The mixed key, stereo.
    pub(crate) buffer: AudioBuffer,
    /// Some source counted this block: the slot hears `buffer` as its key input. Without one
    /// it has no key (an internal detector).
    pub(crate) ready: bool,
}

impl PatternKey {
    /// A key from the channels `sources` and the auxiliary input `external` (with its number
    /// of sources) for blocks of up to `max` frames. Allocates.
    pub(crate) fn new(sources: Box<[u8]>, external: Option<(usize, u32)>, max: usize) -> Self {
        Self {
            sources,
            external,
            buffer: AudioBuffer::new(2, max.max(1)),
            ready: false,
        }
    }

    /// Mixes the block's key from `taps`: the sum of the sources that count, divided by
    /// their number when there are several. Real-time safe.
    fn fill(&mut self, taps: &KeySources<'_>, outside: Option<&Outside<'_>>) {
        let n = taps.frames().min(self.buffer.capacity());
        self.buffer.set_frames(n);
        for ch in 0..2 {
            self.buffer.channel_mut(ch).fill(0.0);
        }
        let mut count = 0u32;
        for &source in self.sources.iter() {
            match taps.tap(source) {
                KeyTap::None => {}
                KeyTap::Silent => count += 1,
                KeyTap::Audio(left, right) => {
                    count += 1;
                    for (ch, input) in [left, right].into_iter().enumerate() {
                        for (y, x) in self.buffer.channel_mut(ch).iter_mut().zip(input) {
                            *y += *x;
                        }
                    }
                }
            }
        }
        if let Some((bus, sources)) = self.external {
            count += sources;
            if let Some(input) = outside.and_then(|o| o.input(bus)) {
                for (ch, input) in input.into_iter().enumerate() {
                    for (y, x) in self.buffer.channel_mut(ch).iter_mut().zip(input) {
                        *y += *x;
                    }
                }
            }
        }
        if count > 1 {
            #[allow(clippy::cast_precision_loss, reason = "source counts are tiny")]
            let share = 1.0 / count as f32;
            for ch in 0..2 {
                for y in self.buffer.channel_mut(ch) {
                    *y *= share;
                }
            }
        }
        self.ready = count > 0;
    }
}

/// Seconds of silent output after which a chain without input stops being processed.
const TAIL_SECONDS: f64 = 2.0;
/// Below this level a block counts as silent.
const SILENCE: f32 = 1.0e-6;

/// The insert chain of one pattern mixer channel.
pub(crate) struct PatternChainHost {
    pub(crate) pattern: u16,
    pub(crate) channel: u8,
    pub(crate) chain: ClipChainRt,
    /// Frames of silence since the chain last had input or produced sound.
    quiet: u64,
    /// Frames of silence after which the chain sleeps.
    sleep: u64,
}

impl PatternChainHost {
    pub(crate) fn new(pattern: u16, channel: u8, chain: ClipChainRt, sample_rate: f64) -> Self {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "two seconds of frames at a positive sample rate"
        )]
        let sleep = (sample_rate.max(1.0) * TAIL_SECONDS) as u64;
        Self {
            pattern,
            channel,
            chain,
            // Asleep until something feeds the channel.
            quiet: sleep,
            sleep,
        }
    }

    fn ringing(&self) -> bool {
        self.quiet < self.sleep
    }

    /// Forgets the tail (the processors were reset).
    pub(crate) fn silence(&mut self) {
        self.quiet = self.sleep;
    }

    /// Carries the tail state over from the chain's host in the previous plan, and the running
    /// trims and learned match of the same slots.
    pub(crate) fn carry_from(&mut self, old: &Self) {
        self.quiet = old.quiet.min(self.sleep);
        for slot in &mut self.chain.slots {
            if let (Some(levels), Some(old_levels)) = (
                slot.levels.as_mut(),
                old.chain
                    .slots
                    .iter()
                    .find(|s| s.id == slot.id)
                    .and_then(|s| s.levels.as_ref()),
            ) {
                levels.carry_from(old_levels);
            }
        }
    }
}

/// The console stages of one pattern mixer channel.
pub(crate) struct PatternConsoleHost {
    pub(crate) pattern: u16,
    pub(crate) channel: u8,
    pub(crate) console: Box<ConsoleRt>,
    /// The volume gate behind the stages.
    pub(crate) volume_gate: Option<Box<VolumeGateRt>>,
    /// The channel ran in this chunk.
    pub(crate) ran: bool,
    /// The key of a keyed compressor; without one it hears silence.
    pub(crate) key: Option<Box<PatternKey>>,
}

/// What the channels of a linked pattern hear from the rest of the session and give to it in
/// one block (see [`cross`](super::cross)).
pub(crate) struct Outside<'a> {
    /// The auxiliary inputs of the pattern's node.
    pub(crate) inputs: &'a [AudioView<'a>],
    /// How much of the sends this node hears, per frame.
    pub(crate) weight: &'a [f32],
    /// `(channel, auxiliary input)` of the channels that take sends.
    pub(crate) receives: &'a [(u8, usize)],
    /// The ones that hear something this block, one bit per channel.
    pub(crate) receive_mask: u64,
    pub(crate) taps: &'a mut [ChannelTap],
    /// The tapped channels, one bit each.
    pub(crate) tap_mask: u64,
    /// The current chunk: its first frame in the block and its length.
    pub(crate) offset: usize,
    pub(crate) frames: usize,
}

impl Outside<'_> {
    /// Auxiliary input `bus` over the current chunk, left and right.
    fn input(&self, bus: usize) -> Option<[&[f32]; 2]> {
        let view = self.inputs.get(bus)?;
        let chunk = self.offset..self.offset + self.frames;
        let left = view.get_channel(0)?.get(chunk.clone())?;
        let right = view.get_channel(1).and_then(|c| c.get(chunk));
        Some([left, right.unwrap_or(left)])
    }
}

/// Stretches of one chunk with their own place in time ([`Timeline`]): a pattern loop as short
/// as an eighth of a chunk is the most that is followed exactly.
const STRETCHES: usize = 8;

/// Where the current chunk sits in time: `(first frame, timeline sample)` of each stretch, in
/// order; none while nothing moves. Song mode has one stretch, a Pattern mode chunk one more
/// per loop end inside it.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Timeline {
    stretches: [(usize, i64); STRETCHES],
    len: usize,
}

impl Timeline {
    /// Adds a stretch; more than [`STRETCHES`] run on with the last one.
    fn push(&mut self, frame: usize, position: i64) {
        if let Some(slot) = self.stretches.get_mut(self.len) {
            *slot = (frame, position);
            self.len += 1;
        }
    }

    /// Runs `gate` over one chunk of a channel. Real-time safe.
    fn run(
        &self,
        gate: &mut VolumeGateRt,
        left: &mut [f32],
        right: &mut [f32],
        tempo: &crate::tempo::TempoMap,
        standing_at: hyperion_core::SampleTime,
    ) {
        let n = left.len().min(right.len());
        let stretches = self.stretches.get(..self.len).unwrap_or_default();
        if stretches.is_empty() {
            let time = GateTime {
                tempo,
                position: standing_at.0,
                rolling: false,
            };
            with_stereo_view(left, right, n, |view| gate.process(view, time));
            return;
        }
        for (i, &(frame, position)) in stretches.iter().enumerate() {
            let end = stretches.get(i + 1).map_or(n, |(next, _)| (*next).min(n));
            let (Some(l), Some(r)) = (left.get_mut(frame..end), right.get_mut(frame..end)) else {
                continue;
            };
            let time = GateTime {
                tempo,
                position,
                rolling: true,
            };
            with_stereo_view(l, r, end - frame, |view| gate.process(view, time));
        }
    }
}

/// Runs `stage` over the first `n` frames of `left` and `right` as one stereo view.
fn with_stereo_view(
    left: &mut [f32],
    right: &mut [f32],
    n: usize,
    stage: impl FnOnce(&mut AudioViewMut<'_>),
) {
    let n = n.min(left.len()).min(right.len());
    let pointers = [left.as_mut_ptr(), right.as_mut_ptr()];
    // SAFETY: the two pointers come from two distinct `&mut` slices of at least `n` frames
    // each, borrowed mutably for this whole call, so the ranges are valid, initialised,
    // disjoint and reached only through the view, which does not outlive the call.
    let mut view = unsafe { AudioViewMut::from_raw_parts(&pointers, 0, n) };
    stage(&mut view);
}

fn peak(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0f32, |acc, s| acc.max(s.abs()))
}

/// The pattern mixer inserts of one track for one block.
pub(crate) struct PatternInserts<'a> {
    pub(crate) chains: &'a mut [PatternChainHost],
    pub(crate) consoles: &'a mut [PatternConsoleHost],
    pub(crate) events_out: &'a mut EventBuffer,
    pub(crate) meters: &'a MeterBank,
    /// Tempo for reading slot lanes at the timeline beat.
    pub(crate) tempo: &'a crate::tempo::TempoMap,
    /// Timeline sample and discontinuity of the current chunk ([`ChannelInserts::chunk_at`]).
    pub(crate) chunk: Option<(i64, bool)>,
    /// Where the current chunk sits in time, for the volume gates.
    pub(crate) timeline: Timeline,
    /// The patterns these inserts run for, one bit each: a track's linked patterns run apart
    /// from the others.
    pub(crate) patterns: u64,
    /// The connections of a linked pattern to the rest of the session.
    pub(crate) outside: Option<Outside<'a>>,
}

impl ChannelInserts for PatternInserts<'_> {
    fn process(
        &mut self,
        pattern: usize,
        channel: usize,
        left: &mut [f32],
        right: &mut [f32],
        transport: &TransportInfo,
    ) -> bool {
        let console = self
            .consoles
            .iter_mut()
            .find(|h| usize::from(h.pattern) == pattern && usize::from(h.channel) == channel);
        let host = self
            .chains
            .iter_mut()
            .find(|h| usize::from(h.pattern) == pattern && usize::from(h.channel) == channel);
        let n = left.len().min(right.len());
        if n == 0 || (console.is_none() && host.is_none()) {
            return false;
        }
        let mut console = console;
        if let Some(c) = console.as_deref_mut() {
            with_stereo_view(left, right, n, |view| c.console.input(view));
            self.meters
                .add_pattern_console_input(channel, c.console.input_level());
        }
        if let Some(host) = host {
            run_pattern_chain(
                host,
                left,
                right,
                transport,
                self.chunk,
                self.tempo,
                self.events_out,
                self.meters,
            );
        }
        if let Some(c) = console {
            let PatternConsoleHost { console, key, .. } = &mut *c;
            let key = key.as_deref().map(|k| k.buffer.view());
            with_stereo_view(left, right, n, |view| console.output(view, key.as_ref()));
            self.meters
                .raise_pattern_console_reduction(channel, c.console.reduction());
            c.ran = true;
            if let Some(gate) = c.volume_gate.as_mut() {
                self.timeline
                    .run(gate, left, right, self.tempo, transport.position);
            }
        }
        true
    }

    fn chunk_at(&mut self, position: Option<i64>, discontinuity: bool) {
        self.chunk = position.map(|p| (p, discontinuity));
        self.timeline = Timeline::default();
        if let Some(position) = position {
            self.timeline.push(0, position);
        }
        // A channel that was silent in the chunk before comes back at the curve's own value:
        // its gate has nothing to glide from.
        let patterns = self.patterns;
        let mine = |h: &&mut PatternConsoleHost| {
            usize::from(h.pattern) < 64 && patterns & (1u64 << h.pattern) != 0
        };
        for host in self.consoles.iter_mut().filter(mine) {
            if !core::mem::take(&mut host.ran)
                && let Some(gate) = host.volume_gate.as_mut()
            {
                gate.located();
            }
        }
    }

    fn stretch_at(&mut self, frame: usize, position: i64) {
        self.timeline.push(frame, position);
    }

    fn keys(&mut self, pattern: usize, channel: usize, sources: &KeySources<'_>) {
        let outside = self.outside.as_ref();
        if let Some(key) = self
            .consoles
            .iter_mut()
            .find(|h| usize::from(h.pattern) == pattern && usize::from(h.channel) == channel)
            .and_then(|h| h.key.as_deref_mut())
        {
            key.fill(sources, outside);
        }
        let Some(host) = self
            .chains
            .iter_mut()
            .find(|h| usize::from(h.pattern) == pattern && usize::from(h.channel) == channel)
        else {
            return;
        };
        for slot in &mut host.chain.slots {
            if let Some(key) = slot.key.as_deref_mut() {
                key.fill(sources, outside);
            }
        }
    }

    fn ringing(&self, pattern: usize, channel: usize) -> bool {
        self.chains.iter().any(|h| {
            usize::from(h.pattern) == pattern && usize::from(h.channel) == channel && h.ringing()
        })
    }

    fn any_ringing(&self, pattern: usize) -> bool {
        self.chains
            .iter()
            .any(|h| usize::from(h.pattern) == pattern && h.ringing())
    }

    fn listening(&self, pattern: usize) -> u64 {
        if pattern >= 64 || self.patterns & (1u64 << pattern) == 0 {
            return 0;
        }
        // The keyed slots of a pattern without a connection to the outside rest as before.
        let slots = self.chains.iter().filter(|h| {
            let mut keys = h.chain.slots.iter().filter_map(|s| s.key.as_deref());
            keys.any(|k| k.external.is_some())
        });
        let slots = slots.map(|h| (h.pattern, h.channel));
        let consoles = self.consoles.iter().filter(|h| h.key.is_some());
        slots
            .chain(consoles.map(|h| (h.pattern, h.channel)))
            .filter(|&(p, c)| usize::from(p) == pattern && c < 64)
            .fold(0, |mask, (_, c)| mask | 1u64 << c)
    }

    fn chunk_frames(&mut self, offset: usize, frames: usize) {
        if let Some(outside) = self.outside.as_mut() {
            outside.offset = offset;
            outside.frames = frames;
        }
    }

    fn receives(&self, pattern: usize) -> u64 {
        match &self.outside {
            Some(outside) if pattern < 64 && self.patterns & (1u64 << pattern) != 0 => {
                outside.receive_mask
            }
            _ => 0,
        }
    }

    fn receive(&mut self, _pattern: usize, channel: usize, left: &mut [f32], right: &mut [f32]) {
        let Some(outside) = self.outside.as_ref() else {
            return;
        };
        let weight = outside.weight.get(outside.offset..).unwrap_or_default();
        for &(_, bus) in outside
            .receives
            .iter()
            .filter(|(c, _)| usize::from(*c) == channel)
        {
            let Some(input) = outside.input(bus) else {
                continue;
            };
            for (out, input) in [&mut *left, &mut *right].into_iter().zip(input) {
                for ((y, x), w) in out.iter_mut().zip(input).zip(weight) {
                    *y += *x * *w;
                }
            }
        }
    }

    fn tapped(&self, pattern: usize) -> u64 {
        match &self.outside {
            Some(outside) if pattern < 64 && self.patterns & (1u64 << pattern) != 0 => {
                outside.tap_mask
            }
            _ => 0,
        }
    }

    fn tap(&mut self, _pattern: usize, channel: usize, left: &[f32], right: &[f32]) {
        if let Some(outside) = self.outside.as_mut() {
            let offset = outside.offset;
            for tap in outside.taps.iter_mut().filter(|t| t.channel() == channel) {
                tap.write(offset, left, right);
            }
        }
    }
}

/// One channel's insert chain over the block, in place (input gain, slots, output gain, mix).
#[allow(clippy::too_many_arguments, reason = "the block context of one chain")]
fn run_pattern_chain(
    host: &mut PatternChainHost,
    left: &mut [f32],
    right: &mut [f32],
    transport: &TransportInfo,
    chunk: Option<(i64, bool)>,
    tempo: &crate::tempo::TempoMap,
    events_out: &mut EventBuffer,
    meters: &MeterBank,
) {
    let chain = &mut host.chain;
    let n = left.len().min(right.len()).min(chain.wet.capacity());
    if n == 0 {
        return;
    }
    let fed = peak(&left[..n]).max(peak(&right[..n])) > SILENCE;
    chain.wet.set_frames(n);
    chain.wet.channel_mut(0).copy_from_slice(&left[..n]);
    chain.wet.channel_mut(1).copy_from_slice(&right[..n]);
    let automation = chunk.map(|(position, discontinuity)| ChainAutomation {
        position,
        discontinuity,
        tempo,
    });
    let _ = run_chain(
        chain, 0, n, false, automation, transport, events_out, meters,
    );
    let blend = chain.mix < 0.999;
    let (wet_gain, dry_gain) = if blend {
        (chain.output_gain * chain.mix, 1.0 - chain.mix)
    } else {
        (chain.output_gain, 0.0)
    };
    for (ch, out) in [&mut left[..n], &mut right[..n]].into_iter().enumerate() {
        let wet = chain.wet.channel(ch);
        if blend {
            let dry = chain.dry.channel(ch);
            for ((y, w), d) in out.iter_mut().zip(wet).zip(dry) {
                *y = *w * wet_gain + *d * dry_gain;
            }
        } else {
            for (y, w) in out.iter_mut().zip(wet) {
                *y = *w * wet_gain;
            }
        }
    }
    let sounding = fed || peak(&left[..n]).max(peak(&right[..n])) > SILENCE;
    host.quiet = if sounding {
        0
    } else {
        host.quiet.saturating_add(n as u64).min(host.sleep)
    };
}

#[cfg(test)]
mod dry_delay_tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use hyperion_core::{
        BusLayout, PrepareInfo, ProcessContext, ProcessMode, ProcessStatus, Processor,
        ProcessorError, Tail,
    };

    use super::*;
    use crate::plan::{PlanConfig, chain_slot};
    use crate::session::{InsertDesc, InsertId};

    /// Delays by `latency` frames (reported) and doubles the signal.
    struct LatentGain {
        ring: Vec<[f32; 2]>,
        write: usize,
    }

    impl Processor for LatentGain {
        fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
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
            u32::try_from(self.ring.len()).unwrap_or(u32::MAX)
        }
    }

    /// 1.x: the chain-level dry signal is delayed by the chain latency.
    #[test]
    fn a_latent_pattern_chain_at_half_mix_gives_one_peak() {
        const LATENCY: usize = 40;
        const BLOCK: usize = 64;
        let insert = InsertDesc::new(
            InsertId(7),
            Arc::new(|| {
                Box::new(LatentGain {
                    ring: vec![[0.0; 2]; LATENCY],
                    write: 0,
                })
            }),
            BusLayout::stereo_effect(),
        );
        let config = PlanConfig {
            sample_rate: 48_000.0,
            max_block_frames: 64,
            mode: ProcessMode::Offline,
        };
        let built = chain_slot(
            &insert,
            &BTreeSet::new(),
            &std::sync::Arc::default(),
            Tail::default(),
            0,
            &config,
            0,
            false,
            None,
        );
        let Ok((slot, _tail, None)) = built else {
            panic!("the chain slot was not built");
        };
        assert_eq!(slot.latency, 40);
        let slots = vec![slot];
        let chain = ClipChainRt::new(slots, 0.5, 1.0, 1.0, BLOCK);
        assert_eq!(
            chain.dry_delay.as_ref().map(DelayLine::frames),
            Some(LATENCY)
        );
        let mut chains = [PatternChainHost::new(0, 3, chain, 48_000.0)];
        let mut events_out = EventBuffer::with_capacity(16);
        let meters = MeterBank::new(Vec::new(), vec![(InsertId(7), None)]);
        let tempo =
            crate::tempo::TempoMap::constant(48_000.0, 120.0, hyperion_core::TimeSignature::COMMON);
        let mut inserts = PatternInserts {
            chains: &mut chains,
            consoles: &mut [],
            events_out: &mut events_out,
            meters: &meters,
            tempo: &tempo,
            chunk: None,
            timeline: Timeline::default(),
            patterns: u64::MAX,
            outside: None,
        };
        let transport = TransportInfo::default();
        let mut heard = Vec::new();
        for block in 0..3 {
            let mut left = [0.0f32; BLOCK];
            let mut right = [0.0f32; BLOCK];
            if block == 0 {
                left[5] = 1.0;
                right[5] = 1.0;
            }
            assert!(inserts.process(0, 3, &mut left, &mut right, &transport));
            assert!(left.iter().zip(&right).all(|(l, r)| (l - r).abs() < 1e-7));
            heard.extend_from_slice(&left);
        }
        // Wet (2.0) and dry (1.0) both arrive at frame 5 + 40: 2 * 0.5 + 1 * 0.5.
        for (i, s) in heard.iter().enumerate() {
            let expected = if i == 5 + LATENCY { 1.5 } else { 0.0 };
            assert!((s - expected).abs() < 1e-6, "frame {i}: {s}");
        }
    }

    /// 1.x: a slot that holds a plug-in blends its output with
    /// what entered the slot by the slot's amount, the dry share held back by the slot's
    /// latency. The chain itself is fully wet here.
    #[test]
    fn a_slot_of_a_pattern_chain_blends_by_its_own_mix() {
        const LATENCY: usize = 40;
        const BLOCK: usize = 64;
        let mut insert = InsertDesc::new(
            InsertId(7),
            Arc::new(|| {
                Box::new(LatentGain {
                    ring: vec![[0.0; 2]; LATENCY],
                    write: 0,
                })
            }),
            BusLayout::stereo_effect(),
        );
        insert.mix = 0.25;
        let config = PlanConfig {
            sample_rate: 48_000.0,
            max_block_frames: 64,
            mode: ProcessMode::Offline,
        };
        let built = chain_slot(
            &insert,
            &BTreeSet::new(),
            &std::sync::Arc::default(),
            Tail::default(),
            0,
            &config,
            0,
            false,
            None,
        );
        let Ok((slot, _tail, None)) = built else {
            panic!("the chain slot was not built");
        };
        assert!(slot.dry.is_some(), "a blending slot keeps a dry copy");
        let slots = vec![slot];
        let chain = ClipChainRt::new(slots, 1.0, 1.0, 1.0, BLOCK);
        let mut chains = [PatternChainHost::new(0, 3, chain, 48_000.0)];
        let mut events_out = EventBuffer::with_capacity(16);
        let meters = MeterBank::new(Vec::new(), vec![(InsertId(7), None)]);
        let tempo =
            crate::tempo::TempoMap::constant(48_000.0, 120.0, hyperion_core::TimeSignature::COMMON);
        let mut inserts = PatternInserts {
            chains: &mut chains,
            consoles: &mut [],
            events_out: &mut events_out,
            meters: &meters,
            tempo: &tempo,
            chunk: None,
            timeline: Timeline::default(),
            patterns: u64::MAX,
            outside: None,
        };
        let transport = TransportInfo::default();
        let mut heard = Vec::new();
        for block in 0..3 {
            let mut left = [0.0f32; BLOCK];
            let mut right = [0.0f32; BLOCK];
            if block == 0 {
                left[5] = 1.0;
                right[5] = 1.0;
            }
            assert!(inserts.process(0, 3, &mut left, &mut right, &transport));
            heard.extend_from_slice(&left);
        }
        // Wet (2.0) and dry (1.0) meet at frame 5 + 40: 2 * 0.25 + 1 * 0.75.
        for (i, s) in heard.iter().enumerate() {
            let expected = if i == 5 + LATENCY { 1.25 } else { 0.0 };
            assert!((s - expected).abs() < 1e-6, "frame {i}: {s}");
        }

        // A fully wet slot (the default) keeps no dry copy.
        insert.mix = 1.0;
        let built = chain_slot(
            &insert,
            &BTreeSet::new(),
            &std::sync::Arc::default(),
            Tail::default(),
            0,
            &config,
            0,
            false,
            None,
        );
        let Ok((slot, _tail, None)) = built else {
            panic!("the chain slot was not built");
        };
        assert!(slot.dry.is_none());
    }
}

#[cfg(test)]
mod console_tests {
    use super::*;
    use crate::console::{ConsoleDesc, ConsoleParam};

    fn run(inserts: &mut PatternInserts<'_>, channel: usize, level: f32) -> (bool, Vec<f32>) {
        let mut left = vec![level; 256];
        let mut right = vec![level; 256];
        let ran = inserts.process(0, channel, &mut left, &mut right, &TransportInfo::default());
        assert_eq!(left, right);
        (ran, left)
    }

    #[test]
    fn a_pattern_channel_console_runs_without_a_chain_and_moves_live() {
        let desc = ConsoleDesc {
            trim_db: -6.0,
            ..ConsoleDesc::default()
        };
        let mut consoles = [PatternConsoleHost {
            pattern: 0,
            channel: 2,
            console: Box::new(ConsoleRt::new(desc, 48_000.0)),
            volume_gate: None,
            ran: false,
            key: None,
        }];
        let mut events_out = EventBuffer::with_capacity(16);
        let meters = MeterBank::new(Vec::new(), Vec::new());
        let tempo =
            crate::tempo::TempoMap::constant(48_000.0, 120.0, hyperion_core::TimeSignature::COMMON);
        let mut inserts = PatternInserts {
            chains: &mut [],
            consoles: &mut consoles,
            events_out: &mut events_out,
            meters: &meters,
            tempo: &tempo,
            chunk: None,
            timeline: Timeline::default(),
            patterns: u64::MAX,
            outside: None,
        };
        // The channel with the console: the trim applies at once (nothing ramps in).
        let (ran, out) = run(&mut inserts, 2, 0.5);
        assert!(ran);
        let half = 0.5 * 10f32.powf(-6.0 / 20.0);
        assert!(out.iter().all(|s| (s - half).abs() < 1e-5), "{}", out[0]);
        // Another channel has neither console nor chain: untouched.
        let (ran, out) = run(&mut inserts, 3, 0.5);
        assert!(!ran);
        assert!(out.iter().all(|s| (*s - 0.5).abs() < 1e-6));
        // A live move of the trim ramps over 20 ms (960 frames), then holds.
        assert!(inserts.consoles[0].console.set(ConsoleParam::TrimDb, 0.0));
        let (_, first) = run(&mut inserts, 2, 0.5);
        assert!(first[255] > half && first[255] < 0.5, "{}", first[255]);
        for _ in 0..4 {
            let _ = run(&mut inserts, 2, 0.5);
        }
        // Take the input meter, so the read below covers the settled block only.
        let _ = meters.pattern_console_input(2);
        let (_, settled) = run(&mut inserts, 2, 0.5);
        assert!(
            settled.iter().all(|s| (s - 0.5).abs() < 1e-5),
            "{}",
            settled[0]
        );
        // Dynamics off: no reduction on the channel's meter row; past the last channel slot there is none.
        assert_eq!(meters.take_pattern_console_reduction(2), Some((0.0, 0.0)));
        assert_eq!(meters.take_pattern_console_reduction(64), None);
        // The input meter reads behind the trim: 0.5 at 0 dB once the live move settled.
        let (peak, rms) = meters.pattern_console_input(2).unwrap();
        assert!(
            (peak[0] - 0.5).abs() < 1e-4 && (rms[1] - 0.5).abs() < 1e-2,
            "{peak:?} {rms:?}"
        );
        assert_eq!(meters.pattern_console_input(3), Some(([0.0; 2], [0.0; 2])));
    }
}
