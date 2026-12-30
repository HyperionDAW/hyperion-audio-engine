//! The processor half: `IComponent`, `IAudioProcessor`, `IConnectionPoint` and
//! `IProcessContextRequirements` over a [`Plugin`].
//!
//! RT: `process` (and `setProcessing`, which some hosts call on the audio thread) take the engine
//! with `try_lock` and never allocate: every buffer is sized in `setActive`, automation lanes
//! keep a fixed capacity, and a block the engine cannot take (a state load holds it) is output
//! as silence. Its events, and those of an empty block, wait for the next block that plays.
//!
//! Every call into the plug-in goes through [`guard`], inside the engine lock: a panic never
//! reaches the host and never leaves the lock poisoned.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use vst3::Steinberg::Vst::IProcessContextRequirements_::Flags_ as Need;
use vst3::Steinberg::Vst::ProcessContext_::StatesAndFlags_ as Ctx;
use vst3::Steinberg::Vst::{
    AudioBusBuffers, BusDirection, BusDirections_, BusInfo, BusInfo_::BusFlags_, BusTypes_,
    Event_::EventTypes_, IAudioProcessor, IAudioProcessorTrait, IComponent, IComponentTrait,
    IConnectionPoint, IConnectionPointTrait, IEventList, IEventListTrait, IMessage,
    IParamValueQueueTrait, IParameterChangesTrait, IProcessContextRequirements,
    IProcessContextRequirementsTrait, IoMode, MediaType, MediaTypes_, ProcessData, ProcessModes_,
    ProcessSetup, RoutingInfo, SpeakerArrangement, SymbolicSampleSizes_,
};
use vst3::Steinberg::{
    FUnknown, IBStream, IPluginBaseTrait, TBool, TUID, int32, kInvalidArgument, kNotImplemented,
    kResultFalse, kResultOk, kResultTrue, tresult, uint32,
};
use vst3::{Class, ComPtr, ComRef, ComWrapper};

use super::{
    Link, MAX_EVENTS, MAX_POINTS, MSG_LATENCY, MSG_MONITOR, Spec, copy_wstring, guard, lock,
    read_stream, tuid, write_stream,
};
use crate::buses::{arrangement, channel_count};
use crate::editor::Monitor;
use crate::events::{midi_event, unit};
use crate::process::Lane;
use crate::state::StateEnvelope;
use crate::{Event, EventBody, Layout, Plugin, ProcessContext, Setup, Transport};

const AUDIO: MediaType = MediaTypes_::kAudio as MediaType;
const EVENT: MediaType = MediaTypes_::kEvent as MediaType;
const INPUT: BusDirection = BusDirections_::kInput as BusDirection;

pub(crate) fn create<P: Plugin>() -> Option<ComPtr<FUnknown>> {
    let spec = Spec::of::<P>()?;
    ComWrapper::new(Component::<P>::new(spec)?).to_com_ptr::<FUnknown>()
}

/// The plug-in and its processing buffers (taken by `process` with `try_lock`).
struct Engine<P> {
    /// Always there; an `Option` so that dropping it can be guarded.
    plugin: Option<P>,
    /// Normalized parameter values after the last block.
    values: Vec<f64>,
    lanes: Vec<Lane>,
    setup: Setup,
    layout: Layout,
    prepared: bool,
    /// The plug-in panicked on the audio thread: silence until the next activation.
    failed: bool,
    /// Main channels (max of input and output), each `max_block` long.
    main: Vec<Vec<f32>>,
    /// Side-chain inputs, each channel `max_block` long.
    aux: Vec<Vec<Vec<f32>>>,
    /// Dry signal history per main channel, `latency + max_block` long.
    dry: Vec<Vec<f32>>,
    dry_pos: usize,
    latency: usize,
    /// The current bypass amount (0 processed, 1 bypassed).
    bypass_mix: f32,
    transport: Transport,
}

impl<P> Drop for Engine<P> {
    fn drop(&mut self) {
        let plugin = self.plugin.take();
        guard(move || drop(plugin));
    }
}

impl<P: Plugin> Engine<P> {
    /// One guarded call into the plug-in.
    fn call<T>(&mut self, f: impl FnOnce(&mut P) -> T) -> Option<T> {
        let plugin = self.plugin.as_mut()?;
        guard(|| f(plugin))
    }

    /// Prepares the plug-in and every buffer; the new latency and tail. `None`: the plug-in
    /// panicked and stays silent.
    fn prepare(&mut self, setup: Setup, layout: Layout, bypass: usize) -> Option<(u32, u32)> {
        self.prepared = false;
        let (latency, tail) = self.call(|p| {
            p.prepare(&setup, &layout);
            (p.latency(), p.tail())
        })?;
        let block = setup.max_block.max(1) as usize;
        let channels = layout.main_inputs.max(layout.main_outputs) as usize;
        self.main = vec![vec![0.0; block]; channels];
        self.aux = layout
            .aux_inputs
            .iter()
            .map(|&n| vec![vec![0.0; block]; n as usize])
            .collect();
        self.setup = setup;
        self.layout = layout;
        self.latency = latency as usize;
        self.resize_dry();
        self.bypass_mix = if self.values.get(bypass).is_some_and(|&v| v >= 0.5) {
            1.0
        } else {
            0.0
        };
        self.failed = false;
        self.prepared = true;
        Some((latency, tail))
    }

    /// Clears the plug-in's and our own history (RT: no allocation).
    fn reset(&mut self) {
        if self.call(Plugin::reset).is_none() {
            self.failed = true;
        }
        for d in &mut self.dry {
            d.fill(0.0);
        }
    }

    fn resize_dry(&mut self) {
        let len = self.latency + self.setup.max_block.max(1) as usize;
        self.dry = vec![vec![0.0; len]; self.main.len()];
        self.dry_pos = 0;
    }

    /// Applies a state; the new latency when it changed, and the tail. `None`: the plug-in
    /// refused its part, and nothing changed.
    fn load(&mut self, spec: &Spec, state: &StateEnvelope) -> Option<(Option<u32>, u32)> {
        let (latency, tail) = self.call(|p| {
            p.load_extra(state.plugin_version, &state.extra)
                .ok()
                .map(|()| (p.latency(), p.tail()))
        })??;
        self.values = values_from_state(spec, state);
        for (lane, (p, &v)) in self
            .lanes
            .iter_mut()
            .zip(spec.table.as_slice().iter().zip(&self.values))
        {
            lane.start = p.to_plain(v);
            lane.points.clear();
        }
        if latency as usize == self.latency {
            return Some((None, tail));
        }
        self.latency = latency as usize;
        if self.prepared {
            self.resize_dry();
        }
        Some((Some(latency), tail))
    }
}

/// The normalized values of a state: saved keys by key, everything else (and what is not a
/// number) at its default.
pub(crate) fn values_from_state(spec: &Spec, state: &StateEnvelope) -> Vec<f64> {
    spec.table
        .as_slice()
        .iter()
        .map(|p| {
            let saved = state.param(p.key).filter(|v| v.is_finite());
            p.to_normalized(saved.unwrap_or(p.default))
        })
        .collect()
}

pub(crate) struct Component<P: Plugin> {
    spec: Arc<Spec>,
    engine: Mutex<Engine<P>>,
    /// The block's events in frame order, after those that waited for it (fixed capacity
    /// `MAX_EVENTS`). Apart from the engine, so that a block it cannot take keeps its events.
    /// Lock order: before `engine`.
    events: Mutex<Vec<Event>>,
    layout: Mutex<Layout>,
    setup: Mutex<Setup>,
    latency: AtomicU32,
    tail: AtomicU32,
    /// A reset the engine could not take at once; the next block does it.
    reset: AtomicBool,
    link: Link,
    /// The live signals for the window with the number they are published under.
    monitor: Option<(Monitor, i64)>,
}

impl<P: Plugin> Class for Component<P> {
    type Interfaces = (
        IComponent,
        IAudioProcessor,
        IConnectionPoint,
        IProcessContextRequirements,
    );
}

impl<P: Plugin> Component<P> {
    /// `None`: the plug-in cannot be made (it panicked).
    fn new(spec: Arc<Spec>) -> Option<Self> {
        let values = spec.defaults();
        let lanes = spec
            .table
            .as_slice()
            .iter()
            .zip(&values)
            .map(|(p, &v)| Lane {
                start: p.to_plain(v),
                points: Vec::with_capacity(MAX_POINTS),
            })
            .collect();
        let layout = spec.buses.default_layout();
        let (plugin, latency, tail, monitor) = guard(|| {
            let plugin = P::new();
            let (latency, tail) = (plugin.latency(), plugin.tail());
            let monitor = plugin.monitor();
            (plugin, latency, tail, monitor)
        })?;
        let monitor = monitor.map(|monitor| {
            let number = monitor.publish();
            (monitor, number)
        });
        let made = Self {
            monitor,
            engine: Mutex::new(Engine {
                plugin: Some(plugin),
                values,
                lanes,
                setup: Setup::default(),
                layout: layout.clone(),
                prepared: false,
                failed: false,
                main: Vec::new(),
                aux: Vec::new(),
                dry: Vec::new(),
                dry_pos: 0,
                latency: latency as usize,
                bypass_mix: 0.0,
                transport: Transport::default(),
            }),
            events: Mutex::new(Vec::with_capacity(MAX_EVENTS)),
            layout: Mutex::new(layout),
            setup: Mutex::new(Setup::default()),
            latency: AtomicU32::new(latency),
            tail: AtomicU32::new(tail),
            reset: AtomicBool::new(false),
            link: Link::default(),
            spec,
        };
        // On macOS the first use of a lock allocates: here, not in the first block.
        drop(lock(&made.events));
        drop(lock(&made.engine));
        Some(made)
    }

    /// Tells the controller where the live signals are (off the audio thread).
    fn announce_monitor(&self) {
        if let Some((_, number)) = &self.monitor {
            self.link.send(MSG_MONITOR, c"number", *number);
        }
    }

    /// Input buses: the main input (when the plug-in has one), then the side-chains.
    fn input_bus_count(&self) -> usize {
        usize::from(self.spec.buses.main_inputs > 0) + self.spec.buses.aux_inputs.len()
    }

    /// The side-chain index of input bus `bus` (`None`: the main input).
    fn aux_of_input(&self, bus: usize) -> Option<usize> {
        if self.spec.buses.main_inputs > 0 {
            bus.checked_sub(1)
        } else {
            Some(bus)
        }
    }

    fn input_channels(layout: &Layout, aux: Option<usize>) -> Option<u32> {
        match aux {
            None => Some(layout.main_inputs),
            Some(i) => layout.aux_inputs.get(i).copied(),
        }
    }
}

/// The host's buses of one direction as a slice.
///
/// # Safety
/// `ptr` is null or points to `count` buses valid for the process call.
unsafe fn bus_slice<'a>(ptr: *mut AudioBusBuffers, count: int32) -> &'a [AudioBusBuffers] {
    match usize::try_from(count) {
        // SAFETY: the caller guarantees `count` valid buses.
        Ok(n) if n > 0 && !ptr.is_null() => unsafe { std::slice::from_raw_parts(ptr, n) },
        _ => &[],
    }
}

/// Channel pointer `c` of a 32-bit bus (null when absent).
fn channel_ptr(bus: &AudioBusBuffers, c: usize) -> *mut f32 {
    if c >= usize::try_from(bus.numChannels).unwrap_or(0) {
        return std::ptr::null_mut();
    }
    // SAFETY: a 32-bit process call: the union holds `numChannels` channel pointers (or null).
    unsafe {
        let channels = bus.__field0.channelBuffers32;
        if channels.is_null() {
            std::ptr::null_mut()
        } else {
            *channels.add(c)
        }
    }
}

/// Adds `event` after every event at or before its frame (RT: no allocation). When full it is
/// dropped; only a note off takes the place of the last note on or key pressure, because a lost
/// one leaves its note hanging.
fn push_event(events: &mut Vec<Event>, event: Event) {
    if events.len() >= events.capacity() {
        let last = matches!(event.body, EventBody::NoteOff { .. })
            .then(|| {
                events.iter().rposition(|e| {
                    matches!(
                        e.body,
                        EventBody::NoteOn { .. } | EventBody::PolyPressure { .. }
                    )
                })
            })
            .flatten();
        let Some(last) = last else {
            return;
        };
        events.remove(last);
    }
    let at = events.partition_point(|e| e.frame <= event.frame);
    events.insert(at, event);
}

/// A host level as `0..=1` (0 when it is not a number).
fn level(value: f32) -> f32 {
    unit(f64::from(value)).unwrap_or(0.0) as f32
}

/// A note event of the host's list as an SDK event.
fn note_event(e: &vst3::Steinberg::Vst::Event) -> Option<EventBody> {
    let ty = u32::from(e.r#type);
    let channel = |c: i16| u8::try_from(c).ok().filter(|&c| c < 16);
    let key = |k: i16| u8::try_from(k).ok().filter(|&k| k < 128);
    if ty == EventTypes_::kNoteOnEvent as u32 {
        // SAFETY: the type says the union holds a note on.
        let n = unsafe { e.__field0.noteOn };
        let (channel, key) = (channel(n.channel)?, key(n.pitch)?);
        Some(if n.velocity > 0.0 {
            EventBody::NoteOn {
                channel,
                key,
                velocity: level(n.velocity),
                tuning: if n.tuning.is_finite() { n.tuning } else { 0.0 },
                note_id: n.noteId,
            }
        } else {
            EventBody::NoteOff {
                channel,
                key,
                velocity: 0.0,
                note_id: n.noteId,
            }
        })
    } else if ty == EventTypes_::kNoteOffEvent as u32 {
        // SAFETY: the type says the union holds a note off.
        let n = unsafe { e.__field0.noteOff };
        Some(EventBody::NoteOff {
            channel: channel(n.channel)?,
            key: key(n.pitch)?,
            velocity: level(n.velocity),
            note_id: n.noteId,
        })
    } else if ty == EventTypes_::kPolyPressureEvent as u32 {
        // SAFETY: the type says the union holds poly pressure.
        let n = unsafe { e.__field0.polyPressure };
        Some(EventBody::PolyPressure {
            channel: channel(n.channel)?,
            key: key(n.pitch)?,
            pressure: level(n.pressure),
            note_id: n.noteId,
        })
    } else {
        None
    }
}

/// Copies `frames` samples of host channel `src` into `dst` (zeros when absent).
fn read_channel(src: *const f32, dst: &mut [f32], frames: usize) {
    let dst = &mut dst[..frames];
    if src.is_null() {
        dst.fill(0.0);
    } else {
        // SAFETY: the host's channel holds `frames` samples for this call; `dst` is our own
        // buffer, so they do not overlap.
        dst.copy_from_slice(unsafe { std::slice::from_raw_parts(src, frames) });
    }
}

/// Writes `src` (or zeros) into host channel `dst`.
fn write_channel(dst: *mut f32, src: Option<&[f32]>, frames: usize) {
    if dst.is_null() {
        return;
    }
    // SAFETY: the host's output channel holds `frames` writable samples for this call; `src` is
    // our own buffer. Raw writes: two host channels may share memory without aliasing a Rust
    // reference.
    unsafe {
        match src {
            Some(src) => std::ptr::copy_nonoverlapping(src.as_ptr(), dst, frames),
            None => std::ptr::write_bytes(dst, 0, frames),
        }
    }
}

/// Zeros every output channel of a block, also one of 64-bit samples (refused in
/// `canProcessSampleSize`, but a host may send it all the same).
fn silence(data: &ProcessData, frames: usize) {
    let frames = if data.symbolicSampleSize == SymbolicSampleSizes_::kSample64 as int32 {
        frames * 2
    } else {
        frames
    };
    // SAFETY: the host provides `numOutputs` output buses for this call.
    for bus in unsafe { bus_slice(data.outputs, data.numOutputs) } {
        for c in 0..usize::try_from(bus.numChannels).unwrap_or(0) {
            write_channel(channel_ptr(bus, c), None, frames);
        }
    }
}

fn transport(data: &ProcessData) -> Transport {
    // SAFETY: the host passes its process context for this call, or null.
    let Some(ctx) = (unsafe { data.processContext.as_ref() }) else {
        return Transport::default();
    };
    let has =
        |flag: vst3::Steinberg::Vst::ProcessContext_::StatesAndFlags| ctx.state & flag as u32 != 0;
    Transport {
        playing: has(Ctx::kPlaying),
        recording: has(Ctx::kRecording),
        // Values a plug-in divides by: only usable ones are passed on.
        tempo: has(Ctx::kTempoValid)
            .then_some(ctx.tempo)
            .filter(|t| t.is_finite() && *t > 0.0),
        time_signature: has(Ctx::kTimeSigValid)
            .then_some((ctx.timeSigNumerator, ctx.timeSigDenominator))
            .filter(|(n, d)| *n > 0 && *d > 0),
        project_frames: ctx.projectTimeSamples,
        project_quarters: has(Ctx::kProjectTimeMusicValid).then_some(ctx.projectTimeMusic),
        bar_start_quarters: has(Ctx::kBarPositionValid).then_some(ctx.barPositionMusic),
        cycle: (has(Ctx::kCycleValid) && has(Ctx::kCycleActive))
            .then_some((ctx.cycleStartMusic, ctx.cycleEndMusic)),
        continuous_frames: has(Ctx::kContTimeValid).then_some(ctx.continousTimeSamples),
    }
}

impl<P: Plugin> Component<P> {
    /// Adds the block's note events (RT: no allocation).
    fn read_notes(&self, events: &mut Vec<Event>, data: &ProcessData, frames: usize) {
        if !self.spec.buses.event_input {
            return;
        }
        // SAFETY: the host passes its event list for this call, or null.
        let Some(list) = (unsafe { ComRef::<IEventList>::from_raw(data.inputEvents) }) else {
            return;
        };
        // SAFETY: plain calls on the host's event list during `process`. An all-zero `Event`
        // is valid (integers, floats and plain unions of them); `getEvent` fills it.
        unsafe {
            for i in 0..list.getEventCount() {
                let mut e: vst3::Steinberg::Vst::Event = std::mem::zeroed();
                if list.getEvent(i, &raw mut e) != kResultOk || e.busIndex != 0 {
                    continue;
                }
                let Some(body) = note_event(&e) else {
                    continue;
                };
                let frame = usize::try_from(e.sampleOffset)
                    .unwrap_or(0)
                    .min(frames.saturating_sub(1)) as u32;
                push_event(events, Event { frame, body });
            }
        }
    }

    /// Adds the block's MIDI controllers, which come as points of hidden parameters (RT: no
    /// allocation).
    fn read_midi(&self, events: &mut Vec<Event>, data: &ProcessData, frames: usize) {
        // SAFETY: the host passes its parameter changes for this call, or null.
        let Some(changes) = (unsafe { ComRef::from_raw(data.inputParameterChanges) }) else {
            return;
        };
        // SAFETY: plain calls on the host's change list during `process`; queues it returns are
        // owned by it and valid for the call.
        unsafe {
            for q in 0..changes.getParameterCount() {
                let Some(queue) = ComRef::from_raw(changes.getParameterData(q)) else {
                    continue;
                };
                let id = queue.getParameterId();
                if self.spec.table.index_of_id(id).is_some()
                    || (id.wrapping_sub(crate::events::MIDI_BASE) as usize)
                        >= self.spec.midi_param_count()
                {
                    continue;
                }
                for point in 0..queue.getPointCount() {
                    let (mut offset, mut value) = (0, 0.0);
                    if queue.getPoint(point, &raw mut offset, &raw mut value) != kResultOk {
                        continue;
                    }
                    let Some(body) = midi_event(id, value) else {
                        continue;
                    };
                    let frame = usize::try_from(offset)
                        .unwrap_or(0)
                        .min(frames.saturating_sub(1)) as u32;
                    push_event(events, Event { frame, body });
                }
            }
        }
    }

    /// Reads the block's parameter changes into the lanes (RT: no allocation).
    fn read_params(&self, engine: &mut Engine<P>, data: &ProcessData, frames: usize) {
        let table = &self.spec.table;
        for (lane, (p, &v)) in engine
            .lanes
            .iter_mut()
            .zip(table.as_slice().iter().zip(&engine.values))
        {
            lane.start = p.to_plain(v);
            lane.points.clear();
        }
        // SAFETY: the host passes its parameter changes for this call, or null.
        let Some(changes) = (unsafe { ComRef::from_raw(data.inputParameterChanges) }) else {
            return;
        };
        // SAFETY: plain calls on the host's change list during `process`; queues it returns are
        // owned by it and valid for the call.
        unsafe {
            for q in 0..changes.getParameterCount() {
                let Some(queue) = ComRef::from_raw(changes.getParameterData(q)) else {
                    continue;
                };
                // Hidden MIDI controller parameters are events: `read_midi`.
                let Some(index) = table.index_of_id(queue.getParameterId()) else {
                    continue;
                };
                let (Some(info), Some(lane)) = (table.get(index), engine.lanes.get_mut(index))
                else {
                    continue;
                };
                for point in 0..queue.getPointCount() {
                    let (mut offset, mut value) = (0, 0.0);
                    if queue.getPoint(point, &raw mut offset, &raw mut value) != kResultOk {
                        continue;
                    }
                    let Some(value) = unit(value) else {
                        continue;
                    };
                    engine.values[index] = value;
                    let frame = usize::try_from(offset)
                        .unwrap_or(0)
                        .min(frames.saturating_sub(1)) as u32;
                    let plain = info.to_plain(value);
                    if lane.points.len() < lane.points.capacity() {
                        lane.points.push((frame, plain));
                    } else if let Some(last) = lane.points.last_mut() {
                        *last = (frame, plain);
                    }
                }
            }
        }
    }

    /// One block (RT).
    fn run(&self, engine: &mut Engine<P>, events: &[Event], data: &ProcessData, frames: usize) {
        // Inputs into our own buffers.
        // SAFETY: the host provides `numInputs` input buses for this call.
        let inputs = unsafe { bus_slice(data.inputs, data.numInputs) };
        let main_inputs = self.spec.buses.main_inputs > 0;
        for (c, buffer) in engine.main.iter_mut().enumerate() {
            let src = if main_inputs {
                inputs
                    .first()
                    .map_or(std::ptr::null_mut(), |b| channel_ptr(b, c))
            } else {
                std::ptr::null_mut()
            };
            read_channel(src, buffer, frames);
        }
        for (i, bus) in engine.aux.iter_mut().enumerate() {
            let host = inputs.get(i + usize::from(main_inputs));
            for (c, buffer) in bus.iter_mut().enumerate() {
                read_channel(
                    host.map_or(std::ptr::null_mut(), |b| channel_ptr(b, c)),
                    buffer,
                    frames,
                );
            }
        }

        // Dry history for soft bypass.
        let ring = engine.dry.first().map_or(0, Vec::len);
        if ring >= frames && ring > 0 {
            for (dry, main) in engine.dry.iter_mut().zip(&engine.main) {
                for (i, &s) in main[..frames].iter().enumerate() {
                    dry[(engine.dry_pos + i) % ring] = s;
                }
            }
        }

        engine.transport = transport(data);
        let Engine {
            plugin: Some(plugin),
            main,
            aux,
            lanes,
            transport,
            setup,
            ..
        } = &mut *engine
        else {
            return;
        };
        let mut ctx = ProcessContext {
            frames,
            main,
            aux,
            lanes,
            events,
            transport,
            setup,
        };
        if guard(|| plugin.process(&mut ctx)).is_none() {
            engine.failed = true;
            silence(data, frames);
            return;
        }

        // Soft bypass: wet against the dry signal delayed by the latency, ramped over the block.
        let target = if engine
            .lanes
            .get(self.spec.bypass)
            .is_some_and(|l| l.points.last().map_or(l.start, |p| p.1) >= 0.5)
        {
            1.0f32
        } else {
            0.0
        };
        let from = engine.bypass_mix;
        if (from > 0.0 || target > 0.0) && ring >= frames && ring > engine.latency {
            let step = (target - from) / frames as f32;
            for (dry, main) in engine.dry.iter().zip(engine.main.iter_mut()) {
                for (i, s) in main[..frames].iter_mut().enumerate() {
                    let mix = from + step * (i + 1) as f32;
                    let d = dry[(engine.dry_pos + i + ring - engine.latency) % ring];
                    *s = *s * (1.0 - mix) + d * mix;
                }
            }
        }
        engine.bypass_mix = target;
        if ring > 0 {
            engine.dry_pos = (engine.dry_pos + frames) % ring;
        }

        // Outputs from our buffers.
        // SAFETY: the host provides `numOutputs` output buses for this call; the bus structs are
        // the host's and writable (`silenceFlags`).
        let outputs = unsafe { bus_slice(data.outputs, data.numOutputs) };
        for (b, bus) in outputs.iter().enumerate() {
            for c in 0..usize::try_from(bus.numChannels).unwrap_or(0) {
                let src = (b == 0)
                    .then(|| engine.main.get(c).map(|m| &m[..frames]))
                    .flatten();
                write_channel(channel_ptr(bus, c), src, frames);
            }
        }
        if !data.outputs.is_null() && data.numOutputs > 0 {
            // SAFETY: the first output bus exists (checked) and is writable for the call.
            unsafe { (*data.outputs).silenceFlags = 0 };
        }
    }
}

impl<P: Plugin> IPluginBaseTrait for Component<P> {
    unsafe fn initialize(&self, context: *mut FUnknown) -> tresult {
        self.link.set_host(context);
        kResultOk
    }

    unsafe fn terminate(&self) -> tresult {
        self.link.clear();
        kResultOk
    }
}

impl<P: Plugin> IComponentTrait for Component<P> {
    unsafe fn getControllerClassId(&self, class_id: *mut TUID) -> tresult {
        if class_id.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: a non-null out-pointer from the host.
        unsafe { *class_id = tuid(&self.spec.info.controller_class_id()) };
        kResultOk
    }

    unsafe fn setIoMode(&self, _mode: IoMode) -> tresult {
        kResultOk
    }

    unsafe fn getBusCount(&self, media: MediaType, dir: BusDirection) -> int32 {
        let input = dir == INPUT;
        if media == AUDIO && input {
            self.input_bus_count() as int32
        } else if media == AUDIO {
            int32::from(self.spec.buses.main_outputs > 0)
        } else if media == EVENT && input {
            int32::from(self.spec.buses.event_input)
        } else {
            0
        }
    }

    unsafe fn getBusInfo(
        &self,
        media: MediaType,
        dir: BusDirection,
        index: int32,
        bus: *mut BusInfo,
    ) -> tresult {
        let Ok(index) = usize::try_from(index) else {
            return kInvalidArgument;
        };
        if bus.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: a non-null out-pointer from the host.
        let bus = unsafe { &mut *bus };
        let input = dir == INPUT;
        let layout = lock(&self.layout).clone();
        let (name, channels, main) = if media == AUDIO && input {
            if index >= self.input_bus_count() {
                return kInvalidArgument;
            }
            let aux = self.aux_of_input(index);
            let name = aux
                .and_then(|i| self.spec.buses.aux_inputs.get(i))
                .map_or("Input", |b| b.name);
            (
                name,
                Self::input_channels(&layout, aux).unwrap_or(0),
                aux.is_none(),
            )
        } else if media == AUDIO && index == 0 && self.spec.buses.main_outputs > 0 {
            ("Output", layout.main_outputs, true)
        } else if media == EVENT && input && index == 0 && self.spec.buses.event_input {
            ("Events", 16, true)
        } else {
            return kInvalidArgument;
        };
        bus.mediaType = media;
        bus.direction = dir;
        bus.channelCount = channels as int32;
        copy_wstring(name, &mut bus.name);
        bus.busType = if main {
            BusTypes_::kMain
        } else {
            BusTypes_::kAux
        } as int32;
        bus.flags = if main {
            BusFlags_::kDefaultActive as uint32
        } else {
            0
        };
        kResultOk
    }

    unsafe fn getRoutingInfo(
        &self,
        _in_info: *mut RoutingInfo,
        _out_info: *mut RoutingInfo,
    ) -> tresult {
        kNotImplemented
    }

    unsafe fn activateBus(
        &self,
        _media: MediaType,
        _dir: BusDirection,
        _index: int32,
        _state: TBool,
    ) -> tresult {
        kResultOk
    }

    unsafe fn setActive(&self, state: TBool) -> tresult {
        // On or off: a fresh start, without the events that still wait.
        lock(&self.events).clear();
        if state != 0 {
            let setup = *lock(&self.setup);
            let layout = lock(&self.layout).clone();
            let prepared = lock(&self.engine).prepare(setup, layout, self.spec.bypass);
            let Some((latency, tail)) = prepared else {
                return kResultFalse;
            };
            self.latency.store(latency, Ordering::Relaxed);
            self.tail.store(tail, Ordering::Relaxed);
            // Again: a host may join the halves before the controller listens.
            self.announce_monitor();
        }
        kResultOk
    }

    unsafe fn setState(&self, stream: *mut IBStream) -> tresult {
        let Some(state) = read_stream(stream).and_then(|b| StateEnvelope::decode(&b).ok()) else {
            return kResultFalse;
        };
        let loaded = lock(&self.engine).load(&self.spec, &state);
        let Some((changed, tail)) = loaded else {
            return kResultFalse;
        };
        self.tail.store(tail, Ordering::Relaxed);
        if let Some(latency) = changed {
            self.latency.store(latency, Ordering::Relaxed);
            self.link.send(MSG_LATENCY, c"frames", i64::from(latency));
        }
        kResultOk
    }

    unsafe fn getState(&self, stream: *mut IBStream) -> tresult {
        // Hold the engine only for the copies: a block that arrives meanwhile is silent.
        let copied = {
            let mut engine = lock(&self.engine);
            let values = engine.values.clone();
            engine.call(|p| p.save_extra()).map(|extra| (values, extra))
        };
        let Some((values, extra)) = copied else {
            return kResultFalse;
        };
        let state = StateEnvelope {
            plugin_version: self.spec.info.state_version,
            params: self
                .spec
                .table
                .as_slice()
                .iter()
                .zip(&values)
                .map(|(p, &v)| (p.key.to_owned(), p.to_plain(v)))
                .collect(),
            extra,
        };
        write_stream(stream, &state.encode())
    }
}

impl<P: Plugin> IAudioProcessorTrait for Component<P> {
    unsafe fn setBusArrangements(
        &self,
        inputs: *mut SpeakerArrangement,
        num_ins: int32,
        outputs: *mut SpeakerArrangement,
        num_outs: int32,
    ) -> tresult {
        let want_outs = usize::from(self.spec.buses.main_outputs > 0);
        if usize::try_from(num_ins).ok() != Some(self.input_bus_count())
            || usize::try_from(num_outs).ok() != Some(want_outs)
        {
            return kResultFalse;
        }
        if (inputs.is_null() && num_ins > 0) || (outputs.is_null() && num_outs > 0) {
            return kInvalidArgument;
        }
        let read = |ptr: *mut SpeakerArrangement, n: usize| -> Vec<u32> {
            if ptr.is_null() || n == 0 {
                return Vec::new();
            }
            // SAFETY: the host passes `n` arrangements.
            unsafe { std::slice::from_raw_parts(ptr, n) }
                .iter()
                .map(|&a| channel_count(a))
                .collect()
        };
        let ins = read(inputs, self.input_bus_count());
        let outs = read(outputs, want_outs);
        let main_in = self.spec.buses.main_inputs > 0;
        let layout = Layout {
            main_inputs: if main_in {
                ins.first().copied().unwrap_or(0)
            } else {
                0
            },
            main_outputs: outs.first().copied().unwrap_or(0),
            aux_inputs: ins.iter().skip(usize::from(main_in)).copied().collect(),
        };
        if guard(|| P::accepts_layout(&layout)) != Some(true) {
            return kResultFalse;
        }
        *lock(&self.layout) = layout;
        kResultTrue
    }

    unsafe fn getBusArrangement(
        &self,
        dir: BusDirection,
        index: int32,
        arr: *mut SpeakerArrangement,
    ) -> tresult {
        let Ok(index) = usize::try_from(index) else {
            return kInvalidArgument;
        };
        if arr.is_null() {
            return kInvalidArgument;
        }
        let layout = lock(&self.layout).clone();
        let channels = if dir == INPUT {
            if index >= self.input_bus_count() {
                return kInvalidArgument;
            }
            Self::input_channels(&layout, self.aux_of_input(index)).unwrap_or(0)
        } else if index == 0 && self.spec.buses.main_outputs > 0 {
            layout.main_outputs
        } else {
            return kInvalidArgument;
        };
        // SAFETY: a non-null out-pointer from the host.
        unsafe { *arr = arrangement(channels) };
        kResultOk
    }

    unsafe fn canProcessSampleSize(&self, size: int32) -> tresult {
        if size == SymbolicSampleSizes_::kSample32 as int32 {
            kResultTrue
        } else {
            kResultFalse
        }
    }

    unsafe fn getLatencySamples(&self) -> uint32 {
        self.latency.load(Ordering::Relaxed)
    }

    unsafe fn setupProcessing(&self, setup: *mut ProcessSetup) -> tresult {
        // SAFETY: the host passes its setup for the call, or null.
        let Some(setup) = (unsafe { setup.as_ref() }) else {
            return kInvalidArgument;
        };
        if setup.symbolicSampleSize != SymbolicSampleSizes_::kSample32 as int32
            || setup.maxSamplesPerBlock <= 0
            || !setup.sampleRate.is_finite()
            || setup.sampleRate <= 0.0
        {
            return kResultFalse;
        }
        *lock(&self.setup) = Setup {
            sample_rate: setup.sampleRate,
            max_block: setup.maxSamplesPerBlock as u32,
            offline: setup.processMode == ProcessModes_::kOffline as int32,
        };
        kResultOk
    }

    unsafe fn setProcessing(&self, state: TBool) -> tresult {
        // RT: some hosts call this on the audio thread.
        if state != 0 {
            // Taken only while a block runs, which a host never does during this call.
            if let Ok(mut events) = self.events.try_lock() {
                events.clear();
            }
            if let Ok(mut engine) = self.engine.try_lock() {
                engine.reset();
            } else {
                self.reset.store(true, Ordering::Relaxed);
            }
        }
        kResultOk
    }

    unsafe fn process(&self, data: *mut ProcessData) -> tresult {
        // SAFETY: the host passes its process data for the call, or null.
        let Some(data) = (unsafe { data.as_ref() }) else {
            return kInvalidArgument;
        };
        let frames = usize::try_from(data.numSamples).unwrap_or(0);
        let Ok(mut events) = self.events.try_lock() else {
            // The host switches the plug-in on or off meanwhile.
            silence(data, frames);
            return kResultOk;
        };
        self.read_notes(&mut events, data, frames);
        self.read_midi(&mut events, data, frames);
        let Ok(mut engine) = self.engine.try_lock() else {
            // A state load or save holds the engine: one silent block. Its events wait for the
            // first frame of the next one.
            for event in events.iter_mut() {
                event.frame = 0;
            }
            silence(data, frames);
            return kResultOk;
        };
        if self.reset.swap(false, Ordering::Relaxed) {
            engine.reset();
        }
        self.read_params(&mut engine, data, frames);
        if frames == 0 {
            // Values are in; the events (all at frame 0) wait for the next block.
            return kResultOk;
        }
        if !engine.prepared
            || engine.failed
            || frames > engine.setup.max_block as usize
            || data.symbolicSampleSize != SymbolicSampleSizes_::kSample32 as int32
        {
            silence(data, frames);
        } else {
            self.run(&mut engine, &events, data, frames);
        }
        events.clear();
        kResultOk
    }

    unsafe fn getTailSamples(&self) -> uint32 {
        self.tail.load(Ordering::Relaxed)
    }
}

impl<P: Plugin> IConnectionPointTrait for Component<P> {
    unsafe fn connect(&self, other: *mut IConnectionPoint) -> tresult {
        let result = self.link.connect(other);
        self.announce_monitor();
        result
    }

    unsafe fn disconnect(&self, _other: *mut IConnectionPoint) -> tresult {
        self.link.disconnect()
    }

    unsafe fn notify(&self, _message: *mut IMessage) -> tresult {
        kResultOk
    }
}

impl<P: Plugin> IProcessContextRequirementsTrait for Component<P> {
    unsafe fn getProcessContextRequirements(&self) -> uint32 {
        (Need::kNeedTempo
            | Need::kNeedTimeSignature
            | Need::kNeedProjectTimeMusic
            | Need::kNeedBarPositionMusic
            | Need::kNeedCycleMusic
            | Need::kNeedTransportState
            | Need::kNeedContinousTimeSamples) as uint32
    }
}
