//! The audio half of a VST3 instance: a [`Processor`] around `IAudioProcessor::process`.
//!
//! * The main bus is processed in place (input and output bus buffers point at the same channels,
//!   as in the legacy host); auxiliary inputs are copied to private buffers because plugins may
//!   write their inputs; auxiliary outputs are written directly when the engine provides them.
//! * Parameter changes arrive sample-accurately as `EventBody::Param` events and as edits from the
//!   controller half (applied at offset 0); MIDI controllers go through `IMidiMapping`.
//! * Output parameter changes and output events are converted back into `events_out`; the last
//!   value of each output parameter is also queued for the controller half.
//! * Outputs are sanitised after every block (non-finite -> 0, clamp to +/-32), as in the legacy
//!   host, so a misbehaving plugin cannot poison the mix.
//! * Plugin calls run inside the crash shield. A fault poisons the instance: the block and every
//!   later one return [`ProcessStatus::Error`] with silent outputs and the plugin is never called
//!   again ([`crate::shield`]).
//! * `prepare`, `release` and drop are plugin main-thread calls (`setupProcessing`, `setActive`);
//!   debug builds assert that they run on the thread that created the instance.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use hyperion_core::{
    AudioBuffer, BusKind, BusLayout, Event, EventBody, PrepareInfo, ProcessContext, ProcessMode,
    ProcessStatus, Processor, ProcessorError, Tail,
};
use vst3::Steinberg::Vst::{
    AudioBusBuffers, AudioBusBuffers__type0, IAudioProcessorTrait, IComponentTrait, IEventList,
    IParameterChanges, ProcessContext as VstProcessContext, ProcessData, ProcessSetup,
    kInfiniteTail,
};
use vst3::Steinberg::int32;

use super::buses::{self, BusSet};
use super::events::{self, Mapped};
use super::host::{FromProcessor, ParamChange};
use super::instance::Vst3Core;
use super::process::{EventList, ParameterChanges, RtObjects};
use super::util::ok;
use crate::reported;

/// Event list capacity per block and direction.
const EVENT_CAPACITY: usize = 1024;
/// Points per parameter queue.
const POINTS_PER_QUEUE: usize = 32;
/// Host automation is expected on a grid of this many samples or coarser; input queues get one
/// point per grid step of the largest block (and never fewer than [`POINTS_PER_QUEUE`]).
const AUTOMATION_GRID: usize = 32;
/// Parameters whose automation is mirrored to the controller half per block.
const MIRROR_CAPACITY: usize = 256;
/// Output parameter queues per block.
const OUTPUT_QUEUES: usize = 64;

/// VST3 enum constants as the field types they are stored in (the bindings use `int` on Windows
/// and `unsigned` elsewhere).
#[allow(
    clippy::cast_possible_truncation,
    clippy::unnecessary_cast,
    reason = "small VST3 enum constants; the alias signedness differs between platforms"
)]
mod consts {
    use vst3::Steinberg::Vst::{
        ProcessContext_::StatesAndFlags_ as F, ProcessModes_, SymbolicSampleSizes_,
    };
    use vst3::Steinberg::int32;

    pub const SAMPLE_32: int32 = SymbolicSampleSizes_::kSample32 as int32;
    pub const REALTIME: int32 = ProcessModes_::kRealtime as int32;
    pub const PREFETCH: int32 = ProcessModes_::kPrefetch as int32;
    pub const OFFLINE: int32 = ProcessModes_::kOffline as int32;
    pub const ALWAYS_VALID: u32 = (F::kTempoValid
        | F::kTimeSigValid
        | F::kProjectTimeMusicValid
        | F::kBarPositionValid
        | F::kCycleValid
        | F::kContTimeValid) as u32;
    pub const PLAYING: u32 = F::kPlaying as u32;
    pub const RECORDING: u32 = F::kRecording as u32;
    pub const CYCLE_ACTIVE: u32 = F::kCycleActive as u32;
    pub const SYSTEM_TIME_VALID: u32 = F::kSystemTimeValid as u32;
}

/// Where a VST3 bus takes its channel memory from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    /// Inactive bus: its full channel count on silent private channels `scratch[s]`, with every
    /// silence flag set. The plugin must not process it, but some read it anyway (one
    /// instrument compares its first input's channel 0 with its output's whenever the input's
    /// silence flags are clear, without checking the channel count), so no pointer in it is null.
    Inactive { scratch: usize },
    /// The in-place main buffer.
    Main,
    /// Auxiliary bus `k` of the core context (`aux_inputs[k]` / `aux_outputs[k]`), backed by
    /// `scratch[s]` when the engine does not provide it.
    Aux { index: usize, scratch: usize },
}

/// Per-direction bus buffers handed to `ProcessData`.
struct Direction {
    buses: Box<[AudioBusBuffers]>,
    ptrs: Box<[Box<[*mut f32]>]>,
    routes: Box<[Route]>,
}

impl Direction {
    fn new(
        list: &[buses::AudioBus],
        kinds: &[BusKind],
        scratch: &mut Vec<AudioBuffer>,
        max_frames: usize,
    ) -> Self {
        let mut ptrs: Vec<Box<[*mut f32]>> = Vec::with_capacity(list.len());
        let mut routes = Vec::with_capacity(list.len());
        let mut layout_pos = 0usize;
        let mut aux = 0usize;
        for bus in list {
            let channels = bus.channels();
            ptrs.push(vec![core::ptr::null_mut(); channels].into_boxed_slice());
            if !bus.active {
                scratch.push(AudioBuffer::new(channels, max_frames));
                routes.push(Route::Inactive {
                    scratch: scratch.len() - 1,
                });
                continue;
            }
            let kind = kinds.get(layout_pos).copied().unwrap_or(BusKind::Aux);
            layout_pos += 1;
            if kind == BusKind::Main {
                routes.push(Route::Main);
            } else {
                scratch.push(AudioBuffer::new(channels, max_frames));
                routes.push(Route::Aux {
                    index: aux,
                    scratch: scratch.len() - 1,
                });
                aux += 1;
            }
        }
        let mut ptrs = ptrs.into_boxed_slice();
        let buses = ptrs
            .iter_mut()
            .zip(&routes)
            .map(|(p, route)| AudioBusBuffers {
                numChannels: int32::try_from(p.len()).unwrap_or(0),
                silenceFlags: if matches!(route, Route::Inactive { .. }) {
                    silence_mask(p.len())
                } else {
                    0
                },
                __field0: AudioBusBuffers__type0 {
                    channelBuffers32: if p.is_empty() {
                        core::ptr::null_mut()
                    } else {
                        p.as_mut_ptr()
                    },
                },
            })
            .collect();
        Self {
            buses,
            ptrs,
            routes: routes.into_boxed_slice(),
        }
    }

    fn count(&self) -> int32 {
        int32::try_from(self.buses.len()).unwrap_or(0)
    }

    fn buses_ptr(&mut self) -> *mut AudioBusBuffers {
        if self.buses.is_empty() {
            core::ptr::null_mut()
        } else {
            self.buses.as_mut_ptr()
        }
    }
}

/// State allocated by `prepare`.
struct Prepared {
    max_frames: u32,
    sample_rate: f64,
    mode: int32,
    /// Spare channels for bus channels the main buffer cannot provide.
    spare: AudioBuffer,
    spare_ptrs: Box<[*mut f32]>,
    inputs: Direction,
    outputs: Direction,
    scratch: Vec<AudioBuffer>,
    rt: RtObjects,
    context: VstProcessContext,
    /// Last automation value per parameter in the current block (fixed capacity).
    automated: Vec<ParamChange>,
    /// Every parameter the host wrote in the current block: automation and controller edits
    /// (fixed capacity). A plugin output on one of them is an echo.
    written: Vec<u32>,
}

/// Audio half of a VST3 plugin instance.
pub struct Vst3Processor {
    core: Arc<Vst3Core>,
    buses: BusSet,
    layout: BusLayout,
    param_count: usize,
    from_controller: hyperion_rt::spsc::Consumer<ParamChange>,
    /// Edits taken from `from_controller` so far (published to `core.delivered` after the
    /// block that carried them).
    taken: u64,
    to_controller: hyperion_rt::spsc::Producer<FromProcessor>,
    prepared: Option<Prepared>,
}

impl core::fmt::Debug for Vst3Processor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Vst3Processor")
            .field("core", &self.core)
            .field("layout", &self.layout)
            .field("prepared", &self.prepared.is_some())
            .finish_non_exhaustive()
    }
}

// SAFETY: the raw channel pointers and `Cell`-based COM objects inside `Prepared` are only used by
// the thread that currently owns the processor (`&mut self`); nothing is shared with other threads
// except `core`, which is `Send + Sync`.
unsafe impl Send for Vst3Processor {}

fn same_shape(a: &BusLayout, b: &BusLayout) -> bool {
    let shape = |l: &BusLayout| -> Vec<(bool, BusKind, hyperion_core::ChannelLayout)> {
        l.inputs
            .iter()
            .map(|b| (true, b.kind, b.layout))
            .chain(l.outputs.iter().map(|b| (false, b.kind, b.layout)))
            .collect()
    };
    shape(a) == shape(b)
}

fn vst_mode(mode: ProcessMode) -> int32 {
    match mode {
        ProcessMode::Realtime => consts::REALTIME,
        ProcessMode::Prefetch => consts::PREFETCH,
        ProcessMode::Offline => consts::OFFLINE,
    }
}

/// Silence flags with one bit per channel set (all bits for 64 channels or more).
fn silence_mask(channels: usize) -> u64 {
    if channels >= 64 {
        u64::MAX
    } else {
        (1u64 << channels) - 1
    }
}

impl Vst3Processor {
    pub(crate) fn new(
        core: Arc<Vst3Core>,
        buses: BusSet,
        param_count: usize,
        from_controller: hyperion_rt::spsc::Consumer<ParamChange>,
        to_controller: hyperion_rt::spsc::Producer<FromProcessor>,
    ) -> Self {
        let (layout, _, _) = buses::core_layout(&buses);
        Self {
            core,
            buses,
            layout,
            param_count,
            from_controller,
            taken: 0,
            to_controller,
            prepared: None,
        }
    }

    /// The negotiated bus layout.
    pub fn layout(&self) -> &BusLayout {
        &self.layout
    }

    fn deactivate(&mut self) {
        self.core.deactivate();
    }

    /// `true` once the plugin faulted inside the crash shield (it is never called again).
    pub fn is_crashed(&self) -> bool {
        self.core.is_poisoned()
    }

    /// Silences every output the block could have written.
    fn silence(ctx: &mut ProcessContext<'_, '_>) {
        ctx.main.clear();
        for view in ctx.aux_outputs.iter_mut() {
            for c in 0..view.num_channels() {
                view.channel_mut(c).fill(0.0);
            }
        }
    }

    fn fill_context(
        context: &mut VstProcessContext,
        ctx: &ProcessContext<'_, '_>,
        sample_rate: f64,
    ) {
        let t = ctx.transport;
        let mut state = consts::ALWAYS_VALID;
        if t.playing {
            state |= consts::PLAYING;
        }
        if t.recording {
            state |= consts::RECORDING;
        }
        if t.looping {
            state |= consts::CYCLE_ACTIVE;
        }
        if t.host_time_ns != 0 {
            state |= consts::SYSTEM_TIME_VALID;
        }
        context.state = state;
        context.sampleRate = if t.sample_rate > 0.0 {
            t.sample_rate
        } else {
            sample_rate
        };
        context.projectTimeSamples = t.position.0;
        context.systemTime = i64::try_from(t.host_time_ns).unwrap_or(i64::MAX);
        context.continousTimeSamples = i64::try_from(t.continuous_frames).unwrap_or(i64::MAX);
        context.projectTimeMusic = t.position_beats;
        context.barPositionMusic = t.bar_start_beats;
        context.cycleStartMusic = t.loop_start_beats;
        context.cycleEndMusic = t.loop_end_beats;
        context.tempo = t.tempo_bpm;
        context.timeSigNumerator = int32::from(t.time_signature.numerator);
        context.timeSigDenominator = int32::from(t.time_signature.denominator);
    }

    /// Converts the block's input events into parameter changes and VST3 events.
    fn collect_inputs(&mut self, ctx: &ProcessContext<'_, '_>, frames: u32) {
        let Some(p) = self.prepared.as_mut() else {
            return;
        };
        p.automated.clear();
        p.written.clear();
        let mut dropped = 0u64;
        while let Some(change) = self.from_controller.pop() {
            self.taken += 1;
            if !p.rt.input_changes.add_point(change.id, 0, change.value) {
                dropped += 1;
            }
            note_written(&mut p.written, change.id);
        }
        let t = ctx.transport;
        let rate = if t.sample_rate > 0.0 {
            t.sample_rate
        } else {
            p.sample_rate
        };
        let beats_per_frame = t.tempo_bpm / (60.0 * rate);
        let last = frames.saturating_sub(1);
        for event in ctx.events_in {
            let frame = event.frame.min(last);
            let offset = int32::try_from(frame).unwrap_or(0);
            if let EventBody::Param { id, value } = event.body {
                // VST3 values are normalised by definition; a stray value must not reach the
                // plugin (stepped parameters stay as they are: the plugin quantises).
                let value = if value.is_finite() {
                    value.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                if !p.rt.input_changes.add_point(id.0, offset, value) {
                    dropped += 1;
                }
                let change = ParamChange { id: id.0, value };
                if let Some(seen) = p.automated.iter_mut().find(|c| c.id == id.0) {
                    *seen = change;
                } else if p.automated.len() < p.automated.capacity() {
                    p.automated.push(change);
                }
                note_written(&mut p.written, id.0);
                continue;
            }
            let ppq = t.position_beats + f64::from(frame) * beats_per_frame;
            match events::map_input(event, offset, ppq, ctx.sysex_in) {
                Mapped::Event(e) => {
                    if usize::from(event.port) < self.buses.event_inputs
                        && !p.rt.input_events.push(e)
                    {
                        dropped += 1;
                    }
                }
                Mapped::Controller {
                    channel,
                    number,
                    value,
                } => {
                    if let Some(id) = self.core.midi_param(channel, number)
                        && !p.rt.input_changes.add_point(id, offset, value)
                    {
                        dropped += 1;
                    }
                }
                Mapped::Nothing => {}
            }
        }
        if dropped > 0 {
            self.core
                .dropped_events
                .fetch_add(dropped, Ordering::Relaxed);
        }
    }

    /// Points every active bus at its channel memory for this block.
    fn bind_buffers(&mut self, ctx: &mut ProcessContext<'_, '_>, frames: usize) {
        let Some(p) = self.prepared.as_mut() else {
            return;
        };
        let main = ctx.main.raw_channels();
        let main_offset = ctx.main.offset();
        let main_channels = main.len();
        // Inputs.
        for ((bus, ptrs), vst) in p
            .inputs
            .routes
            .iter()
            .zip(p.inputs.ptrs.iter_mut())
            .zip(p.inputs.buses.iter_mut())
        {
            match *bus {
                Route::Inactive { scratch } => {
                    // Silent every block: a plugin may have written into it.
                    let buffer = &mut p.scratch[scratch];
                    buffer.set_frames(frames);
                    buffer.clear();
                    for (slot, ptr) in ptrs.iter_mut().zip(buffer.channel_ptrs()) {
                        *slot = *ptr;
                    }
                    vst.silenceFlags = silence_mask(ptrs.len());
                }
                Route::Main => {
                    for (c, slot) in ptrs.iter_mut().enumerate() {
                        *slot = if c < main_channels {
                            // SAFETY: the context guarantees `offset + frames` valid samples.
                            unsafe { main[c].add(main_offset) }
                        } else {
                            p.spare_ptrs[c]
                        };
                    }
                }
                Route::Aux { index, scratch } => {
                    let buffer = &mut p.scratch[scratch];
                    buffer.set_frames(frames);
                    let source = ctx.aux_inputs.get(index);
                    for c in 0..buffer.num_channels() {
                        let dst = buffer.channel_mut(c);
                        match source.and_then(|s| s.get_channel(c)) {
                            Some(src) if src.len() >= frames => {
                                dst.copy_from_slice(&src[..frames]);
                            }
                            _ => dst.fill(0.0),
                        }
                    }
                    for (slot, ptr) in ptrs.iter_mut().zip(buffer.channel_ptrs()) {
                        *slot = *ptr;
                    }
                }
            }
        }
        // Outputs.
        for (bus, ptrs) in p.outputs.routes.iter().zip(p.outputs.ptrs.iter_mut()) {
            match *bus {
                Route::Inactive { scratch } => {
                    // Whatever the plugin writes here is discarded.
                    let buffer = &mut p.scratch[scratch];
                    buffer.set_frames(frames);
                    for (slot, ptr) in ptrs.iter_mut().zip(buffer.channel_ptrs()) {
                        *slot = *ptr;
                    }
                }
                Route::Main => {
                    for (c, slot) in ptrs.iter_mut().enumerate() {
                        *slot = if c < main_channels {
                            // SAFETY: as above.
                            unsafe { main[c].add(main_offset) }
                        } else {
                            p.spare_ptrs[c]
                        };
                    }
                }
                Route::Aux { index, scratch } => {
                    let target = ctx
                        .aux_outputs
                        .get(index)
                        .filter(|v| v.num_channels() >= ptrs.len() && v.frames() >= frames);
                    if let Some(view) = target {
                        let raw = view.raw_channels();
                        let offset = view.offset();
                        for (slot, ptr) in ptrs.iter_mut().zip(raw) {
                            // SAFETY: the view covers `offset + frames` samples per channel.
                            *slot = unsafe { ptr.add(offset) };
                        }
                    } else {
                        let buffer = &mut p.scratch[scratch];
                        buffer.set_frames(frames);
                        for (slot, ptr) in ptrs.iter_mut().zip(buffer.channel_ptrs()) {
                            *slot = *ptr;
                        }
                    }
                }
            }
        }
        if main_channels < p.spare.num_channels() {
            p.spare.clear();
        }
    }

    /// Converts the plugin's output events and parameter changes.
    fn collect_outputs(&mut self, ctx: &mut ProcessContext<'_, '_>, frames: u32) {
        let Some(p) = self.prepared.as_ref() else {
            return;
        };
        for e in p.rt.output_events.iter() {
            if let Some(event) = events::map_output(&e, frames) {
                let _ = ctx.events_out.push(event);
            }
        }
        // The controller half follows host automation (last value of the block per parameter);
        // what the plugin reports itself comes after and wins.
        for change in &p.automated {
            let _ = self.to_controller.push(FromProcessor::Automation(*change));
        }
        let last = frames.saturating_sub(1);
        for queue in p.rt.output_changes.queues() {
            let id = queue.id();
            let mut latest = None;
            for (offset, value) in queue.iter() {
                // A value that is no number is not passed on. Others go on as they are: plug-ins
                // report plain values (meters, counters) in read-only parameters.
                if !value.is_finite() {
                    continue;
                }
                let frame = u32::try_from(offset).unwrap_or(0).min(last);
                let _ = ctx.events_out.push(Event::new(
                    frame,
                    EventBody::Param {
                        id: hyperion_core::ParamId(id),
                        value,
                    },
                ));
                latest = Some(value);
            }
            if let Some(value) = latest {
                let change = ParamChange { id, value };
                let message = if p.written.contains(&id) {
                    FromProcessor::Echo(change)
                } else {
                    FromProcessor::Output(change)
                };
                if self.to_controller.push(message).is_err() {
                    self.core.notices_lost.store(true, Ordering::Release);
                }
            }
        }
    }

    fn sanitize_outputs(&self, ctx: &mut ProcessContext<'_, '_>, frames: usize) {
        let out_channels = self.layout.main_output().map_or(0, |b| b.channels());
        for c in 0..out_channels.min(ctx.main.num_channels()) {
            let channel = ctx.main.channel_mut(c);
            let n = frames.min(channel.len());
            reported::sanitize(&mut channel[..n]);
        }
        for view in ctx.aux_outputs.iter_mut() {
            for c in 0..view.num_channels() {
                let channel = view.channel_mut(c);
                let n = frames.min(channel.len());
                reported::sanitize(&mut channel[..n]);
            }
        }
    }
}

impl Vst3Processor {
    /// [`Processor::prepare`] with `HYPERION_LOAD_TIMING` on: one `plug-in prepare <module>: N ms;
    /// steps: …` line on standard error (the session build that creates a plug-in also
    /// prepares it, on the main thread).
    fn prepare_timed(&mut self, info: &PrepareInfo) -> Result<(), ProcessorError> {
        let _ = crate::load_timing::take();
        let began = std::time::Instant::now();
        let result = self.prepare_steps(info);
        let took = began.elapsed();
        let steps = crate::load_timing::take();
        let module = self.core.module().path().file_stem().map_or_else(
            || "?".to_owned(),
            |stem| stem.to_string_lossy().into_owned(),
        );
        #[allow(clippy::print_stderr, reason = "opt-in developer timing")]
        {
            eprintln!(
                "plug-in prepare {module}: {:.1} ms; steps: {}",
                took.as_secs_f64() * 1000.0,
                crate::load_timing::format(&steps)
            );
        }
        result
    }

    fn prepare_steps(&mut self, info: &PrepareInfo) -> Result<(), ProcessorError> {
        self.core.check_main_thread("prepare");
        {
            let _step = crate::load_timing::step("prepare deactivate");
            self.deactivate();
        }
        self.prepared = None;
        let crashed = || ProcessorError::Other("the plugin crashed and is disabled".into());
        if self.core.is_poisoned() {
            return Err(crashed());
        }
        if !same_shape(&info.layout, &self.layout) {
            let _step = crate::load_timing::step("prepare buses");
            let candidate = buses::candidate_for_layout(&self.buses, &info.layout);
            let core = Arc::clone(&self.core);
            let buses = &mut self.buses;
            let applied = core
                .guarded(|| buses::try_apply(&core.audio, buses, &candidate))
                .ok_or_else(crashed)?;
            if !applied {
                // Back to the layout this half processes with.
                let buses = &mut self.buses;
                core.guarded(|| buses::resettle(&core.component, &core.audio, buses))
                    .ok_or_else(crashed)?;
                self.layout = buses::core_layout(&self.buses).0;
                return Err(ProcessorError::UnsupportedLayout);
            }
            self.layout = buses::core_layout(&self.buses).0;
        }
        let max_frames = info.max_block_frames.max(1);
        let mut setup = ProcessSetup {
            processMode: vst_mode(info.mode),
            symbolicSampleSize: consts::SAMPLE_32,
            maxSamplesPerBlock: int32::try_from(max_frames).unwrap_or(int32::MAX),
            sampleRate: info.sample_rate,
        };
        let step = crate::load_timing::step("prepare setupProcessing");
        // SAFETY: valid setup struct; the component is inactive.
        let result = self
            .core
            .guarded(|| unsafe { self.core.audio.setupProcessing(&raw mut setup) })
            .ok_or_else(crashed)?;
        drop(step);
        if !ok(result) {
            return Err(ProcessorError::Other("setupProcessing rejected".into()));
        }
        let step = crate::load_timing::step("prepare activate buses");
        self.core
            .guarded(|| buses::activate_buses(&self.core.component, &self.buses))
            .ok_or_else(crashed)?;
        drop(step);

        let frames = usize::try_from(max_frames).unwrap_or(usize::MAX);
        let mut scratch = Vec::new();
        let in_kinds: Vec<BusKind> = self.layout.inputs.iter().map(|b| b.kind).collect();
        let out_kinds: Vec<BusKind> = self.layout.outputs.iter().map(|b| b.kind).collect();
        let inputs = Direction::new(&self.buses.inputs, &in_kinds, &mut scratch, frames);
        let outputs = Direction::new(&self.buses.outputs, &out_kinds, &mut scratch, frames);
        let spare_channels = self
            .buses
            .inputs
            .iter()
            .chain(&self.buses.outputs)
            .map(buses::AudioBus::channels)
            .max()
            .unwrap_or(0);
        let mut spare = AudioBuffer::new(spare_channels, frames);
        let spare_ptrs: Box<[*mut f32]> = spare.channel_ptrs().into();
        let rt = RtObjects {
            input_changes: vst3::ComWrapper::new(ParameterChanges::new(
                self.param_count.clamp(16, 1024),
                POINTS_PER_QUEUE.max(frames / AUTOMATION_GRID + 2),
            )),
            output_changes: vst3::ComWrapper::new(ParameterChanges::new(
                OUTPUT_QUEUES,
                POINTS_PER_QUEUE,
            )),
            input_events: vst3::ComWrapper::new(EventList::new(
                EVENT_CAPACITY,
                events::zero_event(),
            )),
            output_events: vst3::ComWrapper::new(EventList::new(
                EVENT_CAPACITY,
                events::zero_event(),
            )),
        };
        // SAFETY: `ProcessContext` is plain data; zero is valid.
        let context: VstProcessContext = unsafe { core::mem::zeroed() };

        let step = crate::load_timing::step("prepare setActive");
        // SAFETY: the component is set up; activation is balanced in `deactivate`.
        let result = self
            .core
            .guarded(|| unsafe { self.core.component.setActive(1) })
            .ok_or_else(crashed)?;
        drop(step);
        if !ok(result) {
            return Err(ProcessorError::Other("setActive(true) rejected".into()));
        }
        self.core.active.store(true, Ordering::Release);
        {
            let _step = crate::load_timing::step("prepare latency and tail");
            self.core.refresh_latency_and_tail();
        }
        let step = crate::load_timing::step("prepare setProcessing");
        self.core
            // SAFETY: the component is active.
            .guarded(|| unsafe { self.core.audio.setProcessing(1) })
            .ok_or_else(crashed)?;
        drop(step);
        self.core.processing.store(true, Ordering::Release);

        self.prepared = Some(Prepared {
            max_frames,
            sample_rate: info.sample_rate,
            mode: vst_mode(info.mode),
            spare,
            spare_ptrs,
            inputs,
            outputs,
            scratch,
            rt,
            context,
            automated: Vec::with_capacity(self.param_count.clamp(16, MIRROR_CAPACITY)),
            written: Vec::with_capacity(self.param_count.clamp(16, MIRROR_CAPACITY)),
        });
        Ok(())
    }
}

impl Processor for Vst3Processor {
    fn prepare(&mut self, info: &PrepareInfo) -> Result<(), ProcessorError> {
        if crate::load_timing::enabled() {
            self.prepare_timed(info)
        } else {
            self.prepare_steps(info)
        }
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        // Host callbacks the plugin makes from here must not wake the host loop.
        let _scope = crate::wake::ProcessScope::enter();
        let Some(max_frames) = self.prepared.as_ref().map(|p| p.max_frames) else {
            Self::silence(ctx);
            return ProcessStatus::Error;
        };
        if self.core.is_poisoned() {
            Self::silence(ctx);
            return ProcessStatus::Error;
        }
        if self.core.reset_requested.swap(false, Ordering::AcqRel) {
            self.reset();
        }
        let frames = ctx
            .frames
            .min(max_frames)
            .min(u32::try_from(ctx.main.frames()).unwrap_or(0));
        if frames == 0 {
            return ProcessStatus::Continue;
        }
        let n = usize::try_from(frames).unwrap_or(0);
        if let Some(p) = self.prepared.as_ref() {
            p.rt.input_changes.clear();
            p.rt.output_changes.clear();
            p.rt.input_events.clear();
            p.rt.output_events.clear();
        }
        self.collect_inputs(ctx, frames);
        self.bind_buffers(ctx, n);

        let Some(p) = self.prepared.as_mut() else {
            return ProcessStatus::Error;
        };
        Self::fill_context(&mut p.context, ctx, p.sample_rate);
        let mut data = ProcessData {
            processMode: p.mode,
            symbolicSampleSize: consts::SAMPLE_32,
            numSamples: int32::try_from(frames).unwrap_or(0),
            numInputs: p.inputs.count(),
            numOutputs: p.outputs.count(),
            inputs: p.inputs.buses_ptr(),
            outputs: p.outputs.buses_ptr(),
            inputParameterChanges: RtObjects::ptr::<_, IParameterChanges>(&p.rt.input_changes),
            outputParameterChanges: RtObjects::ptr::<_, IParameterChanges>(&p.rt.output_changes),
            inputEvents: if self.buses.event_inputs > 0 {
                RtObjects::ptr::<_, IEventList>(&p.rt.input_events)
            } else {
                core::ptr::null_mut()
            },
            outputEvents: if self.buses.event_outputs > 0 {
                RtObjects::ptr::<_, IEventList>(&p.rt.output_events)
            } else {
                core::ptr::null_mut()
            },
            processContext: &raw mut p.context,
        };
        let audio = &self.core.audio;
        let completed = self
            .core
            // SAFETY: every pointer in `data` refers to memory owned by `self.prepared` or by the
            // context and stays valid for the duration of the call.
            .guarded(|| unsafe { audio.process(&raw mut data) })
            .is_some();
        if !completed {
            Self::silence(ctx);
            return ProcessStatus::Error;
        }
        // The plug-in has the edits taken for this block (`host_edits_in_flight`).
        self.core.delivered.store(self.taken, Ordering::Release);

        self.collect_outputs(ctx, frames);
        self.sanitize_outputs(ctx, n);
        ProcessStatus::Continue
    }

    fn reset(&mut self) {
        if self.core.processing.load(Ordering::Acquire) {
            // SAFETY: the processor is active; toggling processing asks the plugin to reset its
            // DSP state (the documented real-time-thread call).
            self.core.guarded(|| unsafe {
                self.core.audio.setProcessing(0);
                self.core.audio.setProcessing(1);
            });
        }
        if let Some(p) = self.prepared.as_mut() {
            for buffer in &mut p.scratch {
                buffer.clear();
            }
        }
    }

    fn release(&mut self) {
        self.core.check_main_thread("release");
        self.deactivate();
        self.prepared = None;
    }

    fn latency_frames(&self) -> u32 {
        self.core.latency.load(Ordering::Acquire)
    }

    /// Controller edits wait in the queue: only a processed block hands them to the plug-in.
    fn has_pending_input(&self) -> bool {
        !self.from_controller.is_empty()
    }

    fn tail(&self) -> Tail {
        match self.core.tail.load(Ordering::Acquire) {
            0 => Tail::None,
            n if n == kInfiniteTail => Tail::Infinite,
            n => Tail::Frames(n),
        }
    }
}

impl Drop for Vst3Processor {
    fn drop(&mut self) {
        self.core.check_main_thread("processor drop");
        self.deactivate();
    }
}

/// Records that the host wrote parameter `id` in this block (no allocation: a full list keeps
/// what it has, and an output of a parameter left out is then reported as the plugin's own).
fn note_written(written: &mut Vec<u32>, id: u32) {
    if !written.contains(&id) && written.len() < written.capacity() {
        written.push(id);
    }
}
