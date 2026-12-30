//! The audio half of a CLAP instance: a [`Processor`] around `clap_plugin.process`.
//!
//! * `prepare` activates the plugin on the main thread (`activate(rate, 1, max(32, block))`, as the
//!   legacy host did); `release` and drop stop processing and deactivate it.
//! * Audio is copied into private port buffers before the call and out of them afterwards
//!   (legacy behaviour): input port 0 is fed from the main buffer, input port `k + 1` from
//!   auxiliary input `k`; output port 0 goes to the main buffer, output port `k + 1` to auxiliary
//!   output `k`. Channels the plugin does not produce are silent.
//! * Parameter changes arrive sample-accurately as `EventBody::Param` events (converted to plain
//!   values) and as edits from the controller half (at offset 0). Notes and MIDI follow the
//!   plugin's note dialects ([`super::events`]).
//! * Plugin output events become `events_out`; parameter values and gestures also go to the
//!   controller half. Host automation (`EventBody::Param`) updates the controller's cache too
//!   (last value per block), without a host event.
//! * `PrepareInfo::mode` selects the plugin's render mode (`clap_plugin_render`): offline for
//!   bounces, realtime otherwise.
//! * Controller edits still queued when the plugin stops are delivered through
//!   `clap_plugin_params.flush` right after deactivation, so they never land after edits made
//!   while the plugin is inactive.
//! * `CLAP_PROCESS_ERROR` silences the block and reports [`ProcessStatus::Error`];
//!   `CLAP_PROCESS_SLEEP` maps to [`ProcessStatus::Sleep`]. Outputs are sanitised (non-finite -> 0,
//!   clamp to +/-32) like the VST3 path.
//! * Plugin calls run inside the crash shield; a fault poisons the instance ([`crate::shield`]).
//!   The process path never allocates, locks or blocks.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use clack_extensions::render::RenderMode;
use clack_host::prelude::{PluginAudioConfiguration, PluginAudioProcessor};
use clap_sys::audio_buffer::clap_audio_buffer;
use clap_sys::events::clap_event_transport;
use clap_sys::process::{CLAP_PROCESS_ERROR, CLAP_PROCESS_SLEEP, clap_process};
use hyperion_core::{
    AudioBuffer, BusLayout, Event, EventBody, ParamId, PrepareInfo, ProcessContext, ProcessMode,
    ProcessStatus, Processor, ProcessorError, Tail,
};

use super::events::{self, EventList, FromAudio, Output};
use super::host::{ClapAudio, ClapHost, ClapMainThread, ClapShared};
use super::instance::{ClapCore, INFINITE_TAIL, Port};
use super::params::ParamTable;
use crate::reported;

/// Smallest block size the plugin is activated with (legacy rule).
const MIN_ACTIVATION_FRAMES: u32 = 32;
/// Input event capacity per block (plus two per parameter).
const EVENT_CAPACITY: usize = 2048;
/// Output event capacity per block.
const OUTPUT_EVENT_CAPACITY: usize = 1024;
/// Input slots kept free for the events a core event may expand to (tuning, bank select).
const EVENT_RESERVE: usize = 16;
/// Output events accepted from the flush that delivers leftover edits on deactivation.
const LEFTOVER_OUTPUT_CAPACITY: usize = 512;
/// Parameters whose automation is mirrored to the controller half per block.
const MIRROR_CAPACITY: usize = 256;
/// Parameters whose last value is carried into the next block when a block's events overflow
/// the input list.
const CARRY_CAPACITY: usize = 4096;

/// A host edit for the audio half (normalized value).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ParamChange {
    /// CLAP parameter id.
    pub id: u32,
    /// Normalized value.
    pub value: f64,
}

impl crate::param_queue::QueuedChange for ParamChange {
    fn param(&self) -> u32 {
        self.id
    }
}

/// Private buffers of one direction's ports.
struct PortBuffers {
    buffers: Vec<AudioBuffer>,
    /// Channel pointer arrays, one per port (rewritten every block).
    ptrs: Box<[Box<[*mut f32]>]>,
    /// `clap_audio_buffer` per port.
    raw: Box<[clap_audio_buffer]>,
}

impl PortBuffers {
    fn new(ports: &[Port], frames: usize) -> Self {
        let buffers: Vec<AudioBuffer> = ports
            .iter()
            .map(|p| AudioBuffer::new(p.channels, frames))
            .collect();
        let mut ptrs: Box<[Box<[*mut f32]>]> = ports
            .iter()
            .map(|p| vec![core::ptr::null_mut(); p.channels].into_boxed_slice())
            .collect();
        let raw = ptrs
            .iter_mut()
            .map(|p| clap_audio_buffer {
                data32: p.as_mut_ptr(),
                data64: core::ptr::null_mut(),
                channel_count: u32::try_from(p.len()).unwrap_or(0),
                latency: 0,
                constant_mask: 0,
            })
            .collect();
        Self { buffers, ptrs, raw }
    }

    /// Sets the block length and points the CLAP buffers at the channel memory.
    fn bind(&mut self, frames: usize) {
        let ports = self.buffers.iter_mut().zip(self.ptrs.iter_mut());
        for ((buffer, ptrs), raw) in ports.zip(self.raw.iter_mut()) {
            buffer.set_frames(frames);
            for (slot, ptr) in ptrs.iter_mut().zip(buffer.channel_ptrs()) {
                *slot = *ptr;
            }
            raw.data32 = ptrs.as_mut_ptr();
        }
    }

    fn count(&self) -> u32 {
        u32::try_from(self.raw.len()).unwrap_or(0)
    }

    fn clear(&mut self) {
        for buffer in &mut self.buffers {
            buffer.clear();
        }
    }
}

/// State allocated by `prepare`.
struct Prepared {
    max_frames: u32,
    sample_rate: f64,
    inputs: PortBuffers,
    outputs: PortBuffers,
    in_events: EventList,
    out_events: EventList,
    transport: clap_event_transport,
    params: ParamTable,
    steady_time: u64,
    /// The tail must be re-read on the audio thread.
    tail_dirty: bool,
    /// Last automation value per parameter in the current block (fixed capacity).
    automated: Vec<(u32, f64)>,
    /// Every parameter the host wrote in the current block: automation, controller edits and
    /// carried values (fixed capacity). A plugin output on one of them is an echo.
    written: Vec<u32>,
    /// Last normalised value of each parameter whose change did not fit the input list of the
    /// previous block; delivered at frame 0 of the next one (fixed capacity).
    carry: Vec<(u32, f64)>,
}

/// Audio half of a CLAP plugin instance.
pub struct ClapProcessor {
    core: Arc<ClapCore>,
    layout: BusLayout,
    from_controller: hyperion_rt::spsc::Consumer<ParamChange>,
    to_controller: hyperion_rt::spsc::Producer<FromAudio>,
    /// Controller edits taken from the queue so far (published as `core.delivered`).
    taken: u64,
    audio: Option<PluginAudioProcessor<ClapHost>>,
    prepared: Option<Prepared>,
}

impl core::fmt::Debug for ClapProcessor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ClapProcessor")
            .field("core", &self.core)
            .field("layout", &self.layout)
            .field("prepared", &self.prepared.is_some())
            .finish_non_exhaustive()
    }
}

// SAFETY: the raw pointers inside `Prepared` point at buffers owned by the processor and are only
// used by the thread that currently owns it (`&mut self`); the clack audio processor is `Send`;
// `core` is `Send + Sync`.
unsafe impl Send for ClapProcessor {}

fn audio_handler<'a>(shared: &'a ClapShared, _main: &ClapMainThread<'a>) -> ClapAudio<'a> {
    ClapAudio::new(shared)
}

impl ClapProcessor {
    pub(crate) fn new(
        core: Arc<ClapCore>,
        from_controller: hyperion_rt::spsc::Consumer<ParamChange>,
        to_controller: hyperion_rt::spsc::Producer<FromAudio>,
    ) -> Self {
        let layout = core.ports.layout();
        Self {
            core,
            layout,
            from_controller,
            to_controller,
            taken: 0,
            audio: None,
            prepared: None,
        }
    }

    /// The plugin's bus layout.
    pub fn layout(&self) -> &BusLayout {
        &self.layout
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

    /// Stops processing and deactivates the plugin (main thread). A poisoned plugin, or a call
    /// from the wrong thread, leaks the audio processor instead of calling into the plugin.
    fn deactivate(&mut self) {
        let Some(audio) = self.audio.take() else {
            return;
        };
        self.core.active.store(false, Ordering::Release);
        if self.core.is_poisoned() || !self.core.on_main_thread() {
            core::mem::forget(audio);
            return;
        }
        // On a fault the processor stays inside the shield frame and is leaked.
        let Some(stopped) = self.core.guarded(|| audio.into_stopped()) else {
            return;
        };
        // Release our handle first so that the instance is the sole owner again.
        drop(stopped);
        self.core.main(|instance| {
            let _ = instance.try_deactivate();
        });
        self.deliver_leftovers();
    }

    /// Hands controller edits still in the queue to the stopped plugin (main thread) and reports
    /// its answers to the controller half.
    fn deliver_leftovers(&mut self) {
        if self.from_controller.is_empty() {
            return;
        }
        let table = self.core.param_table();
        let mut input = EventList::with_capacity(self.from_controller.len());
        let mut written = Vec::with_capacity(self.from_controller.len());
        while let Some(change) = self.from_controller.pop() {
            self.taken = self.taken.wrapping_add(1);
            if let Some(slot) = table.find(change.id) {
                let plain = slot.to_plain(change.value);
                input.push(&events::param_value(0, slot.id, slot.cookie, plain));
                written.push(change.id);
            }
        }
        self.core.delivered.store(self.taken, Ordering::Release);
        let mut output = EventList::with_capacity(LEFTOVER_OUTPUT_CAPACITY);
        self.core.flush_params(&input, &mut output);
        for header in output.iter() {
            let message = match events::map_output(header, 1, &table) {
                Some(Output::Param { id, normalized, .. }) if written.contains(&id) => {
                    FromAudio::Echo(ParamId(id), normalized)
                }
                Some(Output::Param { id, normalized, .. }) => {
                    FromAudio::Value(ParamId(id), normalized)
                }
                Some(Output::Gesture { id, begin: true }) => FromAudio::GestureBegin(ParamId(id)),
                Some(Output::Gesture { id, begin: false }) => FromAudio::GestureEnd(ParamId(id)),
                _ => continue,
            };
            if self.to_controller.push(message).is_err() {
                self.core.notices_lost.store(true, Ordering::Release);
            }
        }
    }

    /// Copies the block's inputs into the plugin's input ports.
    fn copy_inputs(p: &mut Prepared, ctx: &ProcessContext<'_, '_>, frames: usize) {
        for (port, buffer) in p.inputs.buffers.iter_mut().enumerate() {
            for c in 0..buffer.num_channels() {
                let dst = buffer.channel_mut(c);
                let src = if port == 0 {
                    (c < ctx.main.num_channels()).then(|| ctx.main.channel(c))
                } else {
                    ctx.aux_inputs.get(port - 1).and_then(|v| v.get_channel(c))
                };
                match src {
                    Some(src) if src.len() >= frames => dst.copy_from_slice(&src[..frames]),
                    _ => dst.fill(0.0),
                }
            }
        }
    }

    /// Copies the plugin's output ports to the block's outputs (silence where it has none).
    fn copy_outputs(p: &Prepared, ctx: &mut ProcessContext<'_, '_>, frames: usize) {
        let main = p.outputs.buffers.first();
        for c in 0..ctx.main.num_channels() {
            let dst = &mut ctx.main.channel_mut(c)[..frames];
            match main.filter(|b| c < b.num_channels()) {
                Some(src) => dst.copy_from_slice(&src.channel(c)[..frames]),
                None => dst.fill(0.0),
            }
        }
        for (k, view) in ctx.aux_outputs.iter_mut().enumerate() {
            let src = p.outputs.buffers.get(k + 1);
            for c in 0..view.num_channels() {
                let channel = view.channel_mut(c);
                let n = frames.min(channel.len());
                match src.filter(|b| c < b.num_channels()) {
                    Some(src) => channel[..n].copy_from_slice(&src.channel(c)[..n]),
                    None => channel[..n].fill(0.0),
                }
            }
        }
    }

    fn sanitize_outputs(ctx: &mut ProcessContext<'_, '_>, frames: usize) {
        for c in 0..ctx.main.num_channels() {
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

    /// Fills the input event list for this block.
    fn collect_inputs(&mut self, ctx: &ProcessContext<'_, '_>, frames: u32) {
        let Some(p) = self.prepared.as_mut() else {
            return;
        };
        p.in_events.clear();
        p.out_events.clear();
        p.written.clear();
        // What overflowed the previous block comes first: the plugin ends up on the last value
        // of every parameter even when one block carried more changes than the list holds.
        let mut kept = 0;
        for i in 0..p.carry.len() {
            let (id, value) = p.carry[i];
            let delivered = match p.params.find(id) {
                Some(slot) => {
                    p.in_events.len() + EVENT_RESERVE < p.in_events.capacity()
                        && p.in_events.push(&events::param_value(
                            0,
                            slot.id,
                            slot.cookie,
                            slot.to_plain(value),
                        ))
                }
                None => true,
            };
            if delivered {
                note_written(&mut p.written, id);
            } else {
                p.carry[kept] = (id, value);
                kept += 1;
            }
        }
        p.carry.truncate(kept);
        // Controller changes go next (frame 0) but leave room for the block's own events; what
        // does not fit stays queued for the next block.
        let room = p
            .in_events
            .capacity()
            .saturating_sub(ctx.events_in.len().saturating_add(EVENT_RESERVE));
        while p.in_events.len() < room {
            let Some(change) = self.from_controller.pop() else {
                break;
            };
            self.taken = self.taken.wrapping_add(1);
            if let Some(slot) = p.params.find(change.id) {
                let plain = slot.to_plain(change.value);
                p.in_events
                    .push(&events::param_value(0, slot.id, slot.cookie, plain));
                note_written(&mut p.written, change.id);
            }
        }
        p.automated.clear();
        let last = frames.saturating_sub(1);
        let notes = self.core.notes;
        let mut dropped = 0u64;
        for event in ctx.events_in {
            let time = event.frame.min(last);
            if let EventBody::Param { id, value } = event.body {
                let value = value.clamp(0.0, 1.0);
                if let Some(seen) = p.automated.iter_mut().find(|(i, _)| *i == id.0) {
                    seen.1 = value;
                } else if p.automated.len() < p.automated.capacity() {
                    p.automated.push((id.0, value));
                }
                note_written(&mut p.written, id.0);
            }
            if !events::push_input(
                &mut p.in_events,
                event,
                time,
                ctx.sysex_in,
                notes,
                &p.params,
            ) {
                // The list is full. Later events are still looked at: a parameter keeps its
                // last value for the next block, everything else is counted as dropped.
                dropped += 1;
                if let EventBody::Param { id, value } = event.body {
                    let value = if value.is_finite() {
                        value.clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    if let Some(seen) = p.carry.iter_mut().find(|(i, _)| *i == id.0) {
                        seen.1 = value;
                    } else if p.carry.len() < p.carry.capacity() {
                        p.carry.push((id.0, value));
                    }
                }
            }
        }
        if dropped > 0 {
            self.core
                .dropped_events
                .fetch_add(dropped, Ordering::Relaxed);
        }
    }

    /// Delivers the plugin's output events.
    fn collect_outputs(&mut self, ctx: &mut ProcessContext<'_, '_>, frames: u32) {
        let Some(p) = self.prepared.as_ref() else {
            return;
        };
        // The controller cache follows host automation (last value of the block per parameter);
        // what the plugin reports itself comes after and wins.
        for &(id, value) in &p.automated {
            let _ = self
                .to_controller
                .push(FromAudio::Automated(ParamId(id), value));
        }
        for header in p.out_events.iter() {
            match events::map_output(header, frames, &p.params) {
                Some(Output::Event(event)) => {
                    let _ = ctx.events_out.push(event);
                }
                Some(Output::Param {
                    frame,
                    id,
                    normalized,
                }) => {
                    let _ = ctx.events_out.push(Event::new(
                        frame,
                        EventBody::Param {
                            id: ParamId(id),
                            value: normalized,
                        },
                    ));
                    let message = if p.written.contains(&id) {
                        FromAudio::Echo(ParamId(id), normalized)
                    } else {
                        FromAudio::Value(ParamId(id), normalized)
                    };
                    if self.to_controller.push(message).is_err() {
                        self.core.notices_lost.store(true, Ordering::Release);
                    }
                }
                Some(Output::Gesture { id, begin }) => {
                    let message = if begin {
                        FromAudio::GestureBegin(ParamId(id))
                    } else {
                        FromAudio::GestureEnd(ParamId(id))
                    };
                    if self.to_controller.push(message).is_err() {
                        self.core.notices_lost.store(true, Ordering::Release);
                    }
                }
                None => {}
            }
        }
    }

    /// Re-reads the tail when it changed (audio thread; once from prepare on the main thread).
    fn refresh_tail(&mut self) {
        let Some(tail_ext) = self.core.ext.tail else {
            return;
        };
        let changed = self
            .core
            .requests
            .tail_changed
            .swap(false, Ordering::AcqRel);
        let Some(p) = self.prepared.as_mut() else {
            return;
        };
        if !(changed || p.tail_dirty) {
            return;
        }
        p.tail_dirty = false;
        // `tail.get` is allowed on the main thread and the audio thread, active or not: prepare
        // reads it too, so the host knows the tail before the first block (its idle rule reads
        // it once per compile).
        let Some(audio) = self.audio.as_mut() else {
            return;
        };
        let handle = audio.plugin_handle();
        if let Some(length) = self.core.guarded(|| tail_ext.get(&handle)) {
            let frames = match length {
                clack_extensions::tail::TailLength::Finite(n) => n,
                clack_extensions::tail::TailLength::Infinite => INFINITE_TAIL,
            };
            self.core.tail.store(frames, Ordering::Release);
        }
    }
}

impl Processor for ClapProcessor {
    fn prepare(&mut self, info: &PrepareInfo) -> Result<(), ProcessorError> {
        self.core.check_main_thread("prepare");
        self.deactivate();
        self.prepared = None;
        let crashed = || ProcessorError::Other("the plugin crashed and is disabled".into());
        if self.core.is_poisoned() {
            return Err(crashed());
        }
        let max_frames = info.max_block_frames.max(MIN_ACTIVATION_FRAMES);
        if let Some(render) = self.core.ext.render {
            let mode = if info.mode == ProcessMode::Offline {
                RenderMode::Offline
            } else {
                RenderMode::Realtime
            };
            // A plugin that does not care declines; that is not an error.
            self.core.main(|i| {
                let _ = render.set(&i.plugin_handle(), mode);
            });
        }
        let config = PluginAudioConfiguration {
            sample_rate: info.sample_rate,
            min_frames_count: 1,
            max_frames_count: max_frames,
        };
        // Activation runs plug-in code on the main thread for as long as the plug-in likes
        // (allocation, file reads): a hang or a fault the shield cannot contain is put on the
        // crash marker.
        let inside = self.core.inside();
        let activated = self
            .core
            .main(|instance| instance.activate(audio_handler, config))
            .ok_or_else(|| {
                if self.core.is_poisoned() {
                    crashed()
                } else {
                    ProcessorError::Other("prepare called off the plugin main thread".into())
                }
            })?;
        drop(inside);
        let stopped = activated
            .map_err(|e| ProcessorError::Other(format!("the plugin refused to activate: {e}")))?;
        self.audio = Some(PluginAudioProcessor::from(stopped));
        self.core.active.store(true, Ordering::Release);
        self.core
            .requests
            .latency_changed
            .store(false, Ordering::Release);
        self.core.refresh_latency();
        if self.core.is_poisoned() {
            self.deactivate();
            return Err(crashed());
        }

        let params = self.core.param_table();
        let frames = usize::try_from(max_frames).unwrap_or(usize::MAX);
        self.prepared = Some(Prepared {
            max_frames,
            sample_rate: info.sample_rate,
            inputs: PortBuffers::new(&self.core.ports.inputs, frames),
            outputs: PortBuffers::new(&self.core.ports.outputs, frames),
            in_events: EventList::with_capacity(EVENT_CAPACITY + params.len() * 2),
            out_events: EventList::with_capacity(OUTPUT_EVENT_CAPACITY),
            // SAFETY: plain data; zero is valid.
            transport: unsafe { core::mem::zeroed() },
            automated: Vec::with_capacity(params.len().clamp(16, MIRROR_CAPACITY)),
            written: Vec::with_capacity(params.len().clamp(16, MIRROR_CAPACITY)),
            carry: Vec::with_capacity(params.len().clamp(16, CARRY_CAPACITY)),
            params,
            steady_time: 0,
            tail_dirty: true,
        });
        // Known before the first block (the host reads it right after prepare), and read again
        // at the first block for a plug-in that only knows it once processing started.
        self.refresh_tail();
        if let Some(p) = self.prepared.as_mut() {
            p.tail_dirty = true;
        }
        if self.core.is_poisoned() {
            self.deactivate();
            return Err(crashed());
        }
        Ok(())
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

        // Start processing on the first block after activation (or after a sleep).
        let Some(audio) = self.audio.as_mut() else {
            Self::silence(ctx);
            return ProcessStatus::Error;
        };
        match self
            .core
            .guarded(|| audio.ensure_processing_started().is_ok())
        {
            Some(true) => {}
            Some(false) => {
                // The plugin refused to start; try again next block (legacy behaviour).
                self.core.start_refused.fetch_add(1, Ordering::Relaxed);
                Self::silence(ctx);
                return ProcessStatus::Continue;
            }
            None => {
                Self::silence(ctx);
                return ProcessStatus::Error;
            }
        }
        self.refresh_tail();

        self.collect_inputs(ctx, frames);
        let Some(p) = self.prepared.as_mut() else {
            return ProcessStatus::Error;
        };
        p.inputs.bind(n);
        p.outputs.bind(n);
        Self::copy_inputs(p, ctx, n);
        events::fill_transport(&mut p.transport, ctx.transport, p.sample_rate);
        let input_events = p.in_events.input();
        let output_events = p.out_events.output();
        let process = clap_process {
            steady_time: i64::try_from(p.steady_time).unwrap_or(-1),
            frames_count: frames,
            transport: &raw const p.transport,
            audio_inputs: if p.inputs.raw.is_empty() {
                core::ptr::null()
            } else {
                p.inputs.raw.as_ptr()
            },
            audio_outputs: if p.outputs.raw.is_empty() {
                core::ptr::null_mut()
            } else {
                p.outputs.raw.as_mut_ptr()
            },
            audio_inputs_count: p.inputs.count(),
            audio_outputs_count: p.outputs.count(),
            in_events: &raw const input_events,
            out_events: &raw const output_events,
        };
        let Some(Ok(started)) = self
            .audio
            .as_mut()
            .map(PluginAudioProcessor::as_started_mut)
        else {
            Self::silence(ctx);
            return ProcessStatus::Error;
        };
        let plugin = started.plugin_handle().as_raw_ptr();
        let status = self.core.guarded(|| {
            // SAFETY: `plugin` is the activated, processing instance; every pointer in `process`
            // refers to memory owned by `self.prepared` or this stack frame and stays valid for
            // the call; the event lists outlive it.
            unsafe { (*plugin).process.map(|f| f(plugin, &raw const process)) }
        });
        self.core.delivered.store(self.taken, Ordering::Release);
        let Some(Some(status)) = status else {
            Self::silence(ctx);
            return ProcessStatus::Error;
        };
        let Some(p) = self.prepared.as_mut() else {
            return ProcessStatus::Error;
        };
        p.steady_time = p.steady_time.wrapping_add(u64::from(frames));
        if status == CLAP_PROCESS_ERROR {
            self.core.process_errors.fetch_add(1, Ordering::Relaxed);
            Self::silence(ctx);
            return ProcessStatus::Error;
        }
        Self::copy_outputs(p, ctx, n);
        self.collect_outputs(ctx, frames);
        Self::sanitize_outputs(ctx, n);
        if status == CLAP_PROCESS_SLEEP {
            ProcessStatus::Sleep
        } else {
            ProcessStatus::Continue
        }
    }

    fn reset(&mut self) {
        if let Some(audio) = self.audio.as_mut() {
            self.core.guarded(|| audio.reset());
        }
        if let Some(p) = self.prepared.as_mut() {
            p.inputs.clear();
            p.outputs.clear();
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
            INFINITE_TAIL => Tail::Infinite,
            n => Tail::Frames(n),
        }
    }
}

impl Drop for ClapProcessor {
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
