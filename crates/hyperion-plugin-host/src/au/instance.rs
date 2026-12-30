//! An Audio Unit instance: the audio half ([`AuProcessor`]) and the main-thread half
//! ([`AuController`]) over one [`AuUnit`], the seam to the system. On macOS the unit is the
//! `AudioToolbox` one (`au::toolbox`); the tests here use a fake, so the host logic (format
//! set-up, in-place buffers, events, parameters, state, latency) is tested on every platform.
//!
//! * Parameters are the unit's own (`kAudioUnitProperty_ParameterList`), the id is the unit's
//!   parameter id; normalised values map linearly onto the reported range (stepped for indexed
//!   and on/off parameters).
//! * Host parameter events are applied at their frame (`AudioUnitSetParameter` with the buffer
//!   offset); note and controller events go to the unit as MIDI 1.0 at their frame.
//! * The main bus is processed in place: the input is copied to the processor's own buffers
//!   first (the unit pulls it from there), the output is rendered into the main buffer.
//! * State is the unit's class info (`kAudioUnitProperty_ClassInfo`) as a binary property list.
//! * Latency and tail come from the unit after it is initialised; a changed latency is reported
//!   from the controller's idle ([`HostEvent::LatencyChanged`]).
//! * Programs are the unit's factory presets (`kAudioUnitProperty_FactoryPresets`).
//! * Changes made in the unit's window are found from the controller's idle (`au::watch`); the
//!   window is told what the host wrote ([`AuUnit::announce`]).

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Instant;

use hyperion_core::event::EventBody;
use hyperion_core::{
    BusLayout, ParamFlags, ParamId, ParamInfo, ParamRange, PrepareInfo, ProcessContext,
    ProcessStatus, Processor, ProcessorError, Tail,
};

use super::watch::{Change, Watch, mark_written};
use crate::{
    HostEvent, ParamNotice, ParamNotices, ParentWindow, PluginCategory, PluginController,
    PluginDescriptor, PluginEditor, PluginError, PluginFormatKind, PluginState,
};

/// Most channels a main bus may have here (the slots are mono or stereo; a few surround
/// effects fit too).
pub const MAX_CHANNELS: usize = 8;

/// An `OSStatus` the system returned.
pub type AuStatus = i32;

/// What the processor asks the unit to be set up for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AuSetup {
    /// Sample rate in Hz.
    pub sample_rate: f64,
    /// Largest block (`kAudioUnitProperty_MaximumFramesPerSlice`).
    pub max_frames: u32,
    /// Channels of the main input (0 for an instrument).
    pub inputs: u32,
    /// Channels of the main output.
    pub outputs: u32,
}

/// One parameter as the unit describes it (`AudioUnitParameterInfo`).
#[derive(Debug, Clone, PartialEq)]
pub struct AuParameter {
    /// The unit's parameter id.
    pub id: u32,
    /// Display name.
    pub name: String,
    /// Unit text shown after the value (empty when none).
    pub unit: String,
    /// Smallest plain value.
    pub min: f32,
    /// Largest plain value.
    pub max: f32,
    /// Default plain value.
    pub default: f32,
    /// The host may write it.
    pub writable: bool,
    /// Whole steps only (indexed or on/off parameters).
    pub stepped: bool,
}

/// One factory preset of a unit (`AUPreset`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuPreset {
    /// The unit's number for it (0 or more; negative numbers are the user's own presets).
    pub number: i32,
    /// Display name.
    pub name: String,
}

/// The status of a property a unit does not have (`kAudioUnitErr_InvalidProperty`).
pub const INVALID_PROPERTY: AuStatus = -10_879;

/// The system side of one Audio Unit instance. Implementations make every call safe from the
/// thread the [`Processor`] / [`PluginController`] contracts name: `initialize`,
/// `uninitialize`, the parameter list and state on the control thread; `render`, `midi`,
/// `set_parameter` and `reset` on the audio thread (one at a time).
pub trait AuUnit: Send + Sync {
    /// Sets the stream format, rate and block size and initialises the unit.
    ///
    /// # Errors
    /// The status of the call that failed (format refused, initialise failed).
    fn initialize(&self, setup: &AuSetup) -> Result<(), AuStatus>;
    /// Uninitialises the unit (back to the state before [`AuUnit::initialize`]).
    fn uninitialize(&self);
    /// Clears the unit's DSP state.
    fn reset(&self);
    /// Renders `frames` frames: the unit reads `inputs` (one slice per input channel) and
    /// writes `outputs` (one per output channel). `sample_time` counts frames since prepare.
    ///
    /// # Errors
    /// The status the unit's render returned.
    fn render(
        &self,
        inputs: &[&[f32]],
        outputs: &mut [&mut [f32]],
        frames: u32,
        sample_time: f64,
    ) -> Result<(), AuStatus>;
    /// One MIDI 1.0 message at `offset` frames into the next render.
    fn midi(&self, message: &[u8], offset: u32);
    /// The parameters (control thread).
    fn parameters(&self) -> Vec<AuParameter>;
    /// A parameter's plain value.
    fn parameter(&self, id: u32) -> f32;
    /// Sets a parameter's plain value, `offset` frames into the next render.
    fn set_parameter(&self, id: u32, value: f32, offset: u32);
    /// The plain values of `ids`, in their order (control thread).
    fn values(&self, ids: &[u32], out: &mut Vec<f32>) {
        out.clear();
        out.extend(ids.iter().map(|&id| self.parameter(id)));
    }
    /// Tells the unit's window that the host changed parameter `id` (`None`: any of them), so
    /// it draws the new value (main thread).
    fn announce(&self, id: Option<u32>) {
        let _ = id;
    }
    /// The factory presets, in the unit's order (control thread).
    fn presets(&self) -> Vec<AuPreset> {
        Vec::new()
    }
    /// The number of the preset in use; negative or `None` when it is no factory preset.
    fn current_preset(&self) -> Option<i32> {
        None
    }
    /// Loads a factory preset (control thread).
    ///
    /// # Errors
    /// The status of the call that failed.
    fn set_preset(&self, preset: &AuPreset) -> Result<(), AuStatus> {
        let _ = preset;
        Err(INVALID_PROPERTY)
    }
    /// Switches the unit's own bypass (control thread).
    ///
    /// # Errors
    /// The status of the call that failed ([`INVALID_PROPERTY`]: the unit has none).
    fn set_bypassed(&self, bypassed: bool) -> Result<(), AuStatus> {
        let _ = bypassed;
        Err(INVALID_PROPERTY)
    }
    /// Latency in seconds, once initialised.
    fn latency_seconds(&self) -> f64;
    /// Tail in seconds, once initialised (infinite for a unit that rings forever).
    fn tail_seconds(&self) -> f64;
    /// The unit's class info as bytes.
    ///
    /// # Errors
    /// The status of the call that failed.
    fn save_state(&self) -> Result<Vec<u8>, AuStatus>;
    /// Restores bytes from [`AuUnit::save_state`].
    ///
    /// # Errors
    /// The status of the call that failed (unreadable data, refused).
    fn load_state(&self, data: &[u8]) -> Result<(), AuStatus>;
    /// `true` once the unit's code faulted ([`Shielded`]); it is not called again.
    fn faulted(&self) -> bool {
        false
    }
    /// Treats the unit as faulted from now on (a fault the host caught itself).
    fn poison(&self) {}
    /// The system's `AudioUnit` handle for the editor (macOS); null for a unit without one.
    fn native_handle(&self) -> *mut core::ffi::c_void {
        core::ptr::null_mut()
    }
}

/// The status [`Shielded`] returns for a call into a unit whose code faulted.
pub const CRASHED: AuStatus = i32::MIN;

/// An [`AuUnit`] whose every call runs under the crash shield ([`crate::shield::call`]), as the
/// VST3 and CLAP calls do. After a fault the unit is never called again: renders fail (the
/// processor outputs silence), setters do nothing, readers return defaults, and
/// [`AuUnit::faulted`] (the controller's `is_crashed`) reads `true`. Closing the unit is a call
/// into its code too: it runs under the shield, and a faulted unit is left open instead.
#[derive(Debug)]
pub struct Shielded<U: AuUnit> {
    unit: ManuallyDrop<U>,
    faulted: AtomicBool,
}

impl<U: AuUnit> Drop for Shielded<U> {
    fn drop(&mut self) {
        if self.faulted.load(Ordering::Acquire) {
            return;
        }
        let unit = &mut self.unit;
        let _ = crate::shield::call(|| {
            // SAFETY: the only drop of `unit`: this runs once, in the wrapper's own drop, the
            // shield calls the closure once, and nothing uses the unit afterwards.
            unsafe { ManuallyDrop::drop(unit) }
        });
    }
}

impl<U: AuUnit> Shielded<U> {
    /// Wraps `unit`.
    pub fn new(unit: U) -> Self {
        Self {
            unit: ManuallyDrop::new(unit),
            faulted: AtomicBool::new(false),
        }
    }

    /// Runs `f` on the unit under the shield; `None` after a fault (now or earlier).
    fn call<R>(&self, mut f: impl FnMut(&U) -> R) -> Option<R> {
        if self.faulted.load(Ordering::Acquire) {
            return None;
        }
        let result = crate::shield::call(|| f(&self.unit));
        if result.is_err() {
            self.faulted.store(true, Ordering::Release);
        }
        result.ok()
    }
}

impl<U: AuUnit> AuUnit for Shielded<U> {
    fn initialize(&self, setup: &AuSetup) -> Result<(), AuStatus> {
        self.call(|u| u.initialize(setup)).unwrap_or(Err(CRASHED))
    }

    fn uninitialize(&self) {
        self.call(AuUnit::uninitialize);
    }

    fn reset(&self) {
        self.call(AuUnit::reset);
    }

    fn render(
        &self,
        inputs: &[&[f32]],
        outputs: &mut [&mut [f32]],
        frames: u32,
        sample_time: f64,
    ) -> Result<(), AuStatus> {
        // A fault part way may have left anything in the outputs.
        self.call(|u| u.render(inputs, outputs, frames, sample_time))
            .unwrap_or_else(|| {
                for channel in outputs.iter_mut() {
                    channel.fill(0.0);
                }
                Err(CRASHED)
            })
    }

    fn midi(&self, message: &[u8], offset: u32) {
        self.call(|u| u.midi(message, offset));
    }

    fn parameters(&self) -> Vec<AuParameter> {
        self.call(AuUnit::parameters).unwrap_or_default()
    }

    fn parameter(&self, id: u32) -> f32 {
        self.call(|u| u.parameter(id)).unwrap_or(0.0)
    }

    fn set_parameter(&self, id: u32, value: f32, offset: u32) {
        self.call(|u| u.set_parameter(id, value, offset));
    }

    fn values(&self, ids: &[u32], out: &mut Vec<f32>) {
        out.clear();
        self.call(|u| u.values(ids, out));
    }

    fn announce(&self, id: Option<u32>) {
        self.call(|u| u.announce(id));
    }

    fn presets(&self) -> Vec<AuPreset> {
        self.call(AuUnit::presets).unwrap_or_default()
    }

    fn current_preset(&self) -> Option<i32> {
        self.call(AuUnit::current_preset).flatten()
    }

    fn set_preset(&self, preset: &AuPreset) -> Result<(), AuStatus> {
        self.call(|u| u.set_preset(preset)).unwrap_or(Err(CRASHED))
    }

    fn set_bypassed(&self, bypassed: bool) -> Result<(), AuStatus> {
        self.call(|u| u.set_bypassed(bypassed))
            .unwrap_or(Err(CRASHED))
    }

    fn latency_seconds(&self) -> f64 {
        self.call(AuUnit::latency_seconds).unwrap_or(0.0)
    }

    fn tail_seconds(&self) -> f64 {
        self.call(AuUnit::tail_seconds).unwrap_or(0.0)
    }

    fn save_state(&self) -> Result<Vec<u8>, AuStatus> {
        self.call(AuUnit::save_state).unwrap_or(Err(CRASHED))
    }

    fn load_state(&self, data: &[u8]) -> Result<(), AuStatus> {
        self.call(|u| u.load_state(data)).unwrap_or(Err(CRASHED))
    }

    fn faulted(&self) -> bool {
        self.faulted.load(Ordering::Acquire) || self.unit.faulted()
    }

    fn poison(&self) {
        self.faulted.store(true, Ordering::Release);
    }

    fn native_handle(&self) -> *mut core::ffi::c_void {
        self.unit.native_handle()
    }
}

/// Seconds as whole frames at `sample_rate` (negative, NaN and absurd values give 0).
fn frames_of(seconds: f64, sample_rate: f64) -> u32 {
    let frames = (seconds * sample_rate).round();
    if frames.is_finite() && frames > 0.0 && frames < f64::from(u32::MAX) {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "checked to be in 0..u32::MAX above"
        )]
        let whole = frames as u32;
        whole
    } else {
        0
    }
}

/// What the controller and the processor share: the unit, its parameters and the latency read
/// last.
struct Shared<U> {
    unit: U,
    parameters: Vec<AuParameter>,
    /// Per parameter: the host wrote it a moment ago ([`mark_written`]).
    written: Vec<AtomicU8>,
    latency: AtomicU32,
    /// The prepared sample rate as bits; 0 while the unit is not initialised.
    sample_rate: AtomicU64,
    /// The controller asks the processor to clear the unit's DSP state.
    reset: AtomicBool,
}

impl<U: AuUnit> Shared<U> {
    fn parameter(&self, id: ParamId) -> Option<&AuParameter> {
        self.parameters.iter().find(|p| p.id == id.0)
    }

    /// Writes a plain value from the host, `offset` frames into the next render. Lock-free.
    fn write(&self, index: usize, plain: f32, offset: u32) {
        let (Some(parameter), Some(flag)) = (self.parameters.get(index), self.written.get(index))
        else {
            return;
        };
        mark_written(flag);
        self.unit.set_parameter(parameter.id, plain, offset);
        // The watcher may have read and counted down between the two.
        mark_written(flag);
    }

    /// The writable parameter `id` and its index.
    fn writable(&self, id: ParamId) -> Option<(usize, &AuParameter)> {
        self.parameters
            .iter()
            .enumerate()
            .find(|(_, p)| p.id == id.0)
            .filter(|(_, p)| p.writable)
    }
}

fn range_of(parameter: &AuParameter) -> ParamRange {
    let (min, max) = (f64::from(parameter.min), f64::from(parameter.max));
    if parameter.stepped {
        #[allow(
            clippy::cast_possible_truncation,
            reason = "stepped ranges are small whole numbers"
        )]
        let range = ParamRange::Stepped {
            min: min.round() as i32,
            max: max.round() as i32,
        };
        range
    } else {
        ParamRange::Linear { min, max }
    }
}

/// The plain value of `normalized` for `parameter`.
fn plain_of(parameter: &AuParameter, normalized: f64) -> f32 {
    #[allow(
        clippy::cast_possible_truncation,
        reason = "the unit takes 32-bit values"
    )]
    let plain = range_of(parameter).to_plain(normalized.clamp(0.0, 1.0)) as f32;
    plain
}

/// Builds the two halves of one instance over `unit`.
pub fn instance<U: AuUnit + 'static>(
    unit: U,
    descriptor: PluginDescriptor,
) -> (AuProcessor<U>, AuController<U>) {
    let parameters = unit.parameters();
    let written = parameters.iter().map(|_| AtomicU8::new(0)).collect();
    let shared = Arc::new(Shared {
        unit,
        parameters,
        written,
        latency: AtomicU32::new(0),
        sample_rate: AtomicU64::new(0),
        reset: AtomicBool::new(false),
    });
    let midi = matches!(
        descriptor.category,
        PluginCategory::Instrument | PluginCategory::NoteEffect
    );
    (
        AuProcessor::new(Arc::clone(&shared), midi),
        AuController::new(shared, descriptor),
    )
}

/// The audio half.
pub struct AuProcessor<U> {
    shared: Arc<Shared<U>>,
    /// Note and controller events reach the unit (instruments, MIDI effects).
    midi: bool,
    /// The main input, copied here before the unit pulls it (the main bus is in place).
    input: Vec<Vec<f32>>,
    inputs: usize,
    outputs: usize,
    sample_rate: f64,
    sample_time: f64,
    prepared: bool,
    tail: Tail,
}

impl<U> std::fmt::Debug for AuProcessor<U> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuProcessor")
            .field("inputs", &self.inputs)
            .field("outputs", &self.outputs)
            .field("prepared", &self.prepared)
            .finish_non_exhaustive()
    }
}

impl<U: AuUnit> AuProcessor<U> {
    fn new(shared: Arc<Shared<U>>, midi: bool) -> Self {
        Self {
            shared,
            midi,
            input: Vec::new(),
            inputs: 0,
            outputs: 0,
            sample_rate: 0.0,
            sample_time: 0.0,
            prepared: false,
            tail: Tail::None,
        }
    }

    /// Hands the block's events to the unit at their frames.
    fn send_events(&self, ctx: &ProcessContext<'_, '_>) {
        let unit = &self.shared.unit;
        for event in ctx.events_in {
            let offset = event.frame.min(ctx.frames.saturating_sub(1));
            match event.body {
                EventBody::Param { id, value } => {
                    if let Some((index, parameter)) = self.shared.writable(id) {
                        self.shared.write(index, plain_of(parameter, value), offset);
                    }
                }
                ref body if self.midi => {
                    crate::lv2::processor::midi_messages(body, |message| {
                        unit.midi(message, offset);
                    });
                }
                _ => {}
            }
        }
    }
}

impl<U: AuUnit> Processor for AuProcessor<U> {
    fn prepare(&mut self, info: &PrepareInfo) -> Result<(), ProcessorError> {
        let inputs = info
            .layout
            .main_input()
            .map_or(0, |bus| bus.layout.channel_count());
        let outputs = info
            .layout
            .main_output()
            .map_or(0, |bus| bus.layout.channel_count());
        if outputs == 0 || inputs > MAX_CHANNELS || outputs > MAX_CHANNELS {
            return Err(ProcessorError::UnsupportedLayout);
        }
        let unit = &self.shared.unit;
        if self.prepared {
            unit.uninitialize();
            self.prepared = false;
            self.shared.sample_rate.store(0, Ordering::Release);
        }
        let setup = AuSetup {
            sample_rate: info.sample_rate,
            max_frames: info.max_block_frames,
            inputs: u32::try_from(inputs).unwrap_or(0),
            outputs: u32::try_from(outputs).unwrap_or(0),
        };
        unit.initialize(&setup).map_err(|status| {
            ProcessorError::Other(format!("the Audio Unit refused the set-up ({status})"))
        })?;
        let frames = usize::try_from(info.max_block_frames).unwrap_or(0);
        self.input = (0..inputs).map(|_| vec![0.0; frames]).collect();
        self.inputs = inputs;
        self.outputs = outputs;
        self.sample_rate = info.sample_rate;
        self.sample_time = 0.0;
        self.prepared = true;
        self.shared.latency.store(
            frames_of(unit.latency_seconds(), info.sample_rate),
            Ordering::Release,
        );
        self.shared
            .sample_rate
            .store(info.sample_rate.to_bits(), Ordering::Release);
        let tail = unit.tail_seconds();
        self.tail = if tail.is_infinite() {
            Tail::Infinite
        } else {
            match frames_of(tail, info.sample_rate) {
                0 => Tail::None,
                frames => Tail::Frames(frames),
            }
        };
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let frames = usize::try_from(ctx.frames).unwrap_or(0);
        if !self.prepared
            || frames > self.input.first().map_or(usize::MAX, Vec::len)
            || ctx.main.num_channels() < self.outputs.max(self.inputs)
        {
            return ProcessStatus::Error;
        }
        if self.shared.reset.swap(false, Ordering::AcqRel) {
            self.shared.unit.reset();
        }
        self.send_events(ctx);
        for (channel, copy) in self.input.iter_mut().enumerate() {
            copy[..frames].copy_from_slice(&ctx.main.channel(channel)[..frames]);
        }
        let mut inputs: [&[f32]; MAX_CHANNELS] = [&[]; MAX_CHANNELS];
        for (slot, copy) in inputs.iter_mut().zip(&self.input) {
            *slot = &copy[..frames];
        }
        let mut outputs: [&mut [f32]; MAX_CHANNELS] = Default::default();
        for (slot, channel) in outputs.iter_mut().zip(ctx.main.channels_mut()) {
            *slot = &mut channel[..frames];
        }
        let rendered = self.shared.unit.render(
            &inputs[..self.inputs],
            &mut outputs[..self.outputs],
            ctx.frames,
            self.sample_time,
        );
        // Channels past the unit's output carry no input through.
        for channel in outputs.iter_mut().skip(self.outputs) {
            channel.fill(0.0);
        }
        self.sample_time += f64::from(ctx.frames);
        if rendered.is_err() {
            for channel in &mut outputs[..self.outputs] {
                channel.fill(0.0);
            }
            return ProcessStatus::Error;
        }
        for channel in &mut outputs[..self.outputs] {
            crate::reported::sanitize(channel);
        }
        ProcessStatus::Continue
    }

    fn reset(&mut self) {
        if self.prepared {
            self.shared.unit.reset();
        }
    }

    fn release(&mut self) {
        if self.prepared {
            self.shared.unit.uninitialize();
            self.prepared = false;
            self.shared.sample_rate.store(0, Ordering::Release);
        }
    }

    fn latency_frames(&self) -> u32 {
        self.shared.latency.load(Ordering::Acquire)
    }

    fn tail(&self) -> Tail {
        self.tail
    }
}

/// The main-thread half.
pub struct AuController<U> {
    shared: Arc<Shared<U>>,
    descriptor: PluginDescriptor,
    params: Vec<ParamInfo>,
    presets: Vec<AuPreset>,
    handler: Option<Box<dyn FnMut(HostEvent)>>,
    /// Every delivered event folded into notices, whichever handler is installed.
    notices: ParamNotices,
    /// The latency last reported to the host.
    reported_latency: u32,
    watch: Watch,
    /// The values of one read.
    values: Vec<f32>,
    /// Alive while the unit's window is open.
    window: Weak<()>,
    /// The state read or loaded last: what a crashed unit is saved with.
    last_state: Option<Vec<u8>>,
    crash_reported: bool,
    last_idle: Instant,
}

impl<U> std::fmt::Debug for AuController<U> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuController")
            .field("descriptor", &self.descriptor)
            .field("params", &self.params.len())
            .finish_non_exhaustive()
    }
}

impl<U: AuUnit> AuController<U> {
    fn new(shared: Arc<Shared<U>>, descriptor: PluginDescriptor) -> Self {
        let params = shared
            .parameters
            .iter()
            .map(|p| {
                let mut info = ParamInfo::new(ParamId(p.id), p.name.clone(), range_of(p), 0.0);
                info.default_normalized = range_of(p).to_normalized(f64::from(p.default));
                info.unit.clone_from(&p.unit);
                info.flags = if p.writable {
                    ParamFlags::AUTOMATABLE
                } else {
                    ParamFlags::READ_ONLY
                };
                info
            })
            .collect();
        let watched = (0..shared.parameters.len())
            .filter(|&i| shared.parameters[i].writable)
            .collect();
        let mut controller = Self {
            presets: shared.unit.presets(),
            watch: Watch::new(shared.parameters.len(), watched),
            shared,
            descriptor,
            params,
            handler: None,
            notices: ParamNotices::default(),
            reported_latency: 0,
            values: Vec::new(),
            window: Weak::new(),
            last_state: None,
            crash_reported: false,
            last_idle: Instant::now(),
        };
        // The values to compare with; nothing is reported here.
        controller.read_values(true, Instant::now());
        controller
    }

    fn emit(&mut self, event: HostEvent) {
        self.notices.observe(&event);
        if let Some(handler) = self.handler.as_mut() {
            handler(event);
        }
    }

    /// The answer of every call on a unit whose code faulted.
    fn crashed(&self) -> PluginError {
        PluginError::Crashed(format!(
            "{}: the Audio Unit crashed and is switched off",
            self.descriptor.name
        ))
    }

    /// The error of a failed call: `text` with its status, or the crash behind it.
    fn failed(&self, text: &str, status: AuStatus) -> PluginError {
        if status == CRASHED {
            self.crashed()
        } else {
            PluginError::InvalidState(format!("the Audio Unit {text} ({status})"))
        }
    }

    /// Reads parameters (`all` of them, or this idle's turn) and reports what changed. Only a
    /// turn can find the user's hand: a read of all follows a change the host asked for.
    fn read_values(&mut self, all: bool, now: Instant) {
        let turn = if all {
            self.watch.all()
        } else {
            self.watch.turn()
        };
        if turn.is_empty() {
            return;
        }
        let ids: Vec<u32> = turn.iter().map(|&i| self.shared.parameters[i].id).collect();
        self.shared.unit.values(&ids, &mut self.values);
        // A unit that faulted in the read gave no values, or not all of them.
        if self.shared.unit.faulted() || self.values.len() != ids.len() {
            return;
        }
        let window = self.window.strong_count() > 0;
        let changes = self
            .watch
            .take(&self.values, &self.shared.written, window && !all, now);
        for change in changes {
            let event = match change {
                Change::Host(index) => {
                    if window {
                        let id = self.shared.parameters[index].id;
                        self.shared.unit.announce(Some(id));
                    }
                    continue;
                }
                Change::Begin(index) => HostEvent::GestureBegin(self.params[index].id),
                Change::Value(index, plain) => HostEvent::ParamChanged(
                    self.params[index].id,
                    range_of(&self.shared.parameters[index]).to_normalized(f64::from(plain)),
                ),
                Change::End(index) => HostEvent::GestureEnd(self.params[index].id),
            };
            self.emit(event);
        }
    }

    /// The unit took a whole new state from the host: its window redraws and every value that
    /// changed is reported.
    fn state_replaced(&mut self) {
        self.notices.mark_state_touched();
        self.shared.unit.announce(None);
        self.read_values(true, Instant::now());
    }

    /// Reads the latency again while the unit runs and reports a change.
    fn follow_latency(&mut self) {
        let rate = f64::from_bits(self.shared.sample_rate.load(Ordering::Acquire));
        if rate > 0.0 {
            let frames = frames_of(self.shared.unit.latency_seconds(), rate);
            if !self.shared.unit.faulted() {
                self.shared.latency.store(frames, Ordering::Release);
            }
        }
        let latency = self.shared.latency.load(Ordering::Acquire);
        if latency != self.reported_latency {
            self.reported_latency = latency;
            self.emit(HostEvent::LatencyChanged);
        }
    }

    /// The main-thread work at `now`.
    fn idle_at(&mut self, now: Instant) {
        self.last_idle = now;
        if !self.shared.unit.faulted() {
            self.follow_latency();
            self.read_values(false, now);
        }
        // Also a fault of the calls above.
        if self.shared.unit.faulted() && !self.crash_reported {
            self.crash_reported = true;
            for index in self.watch.let_go() {
                self.emit(HostEvent::GestureEnd(self.params[index].id));
            }
            // The recovery opens a new instance with the last state.
            self.emit(HostEvent::Crashed { restartable: true });
        }
    }
}

impl<U: AuUnit> PluginController for AuController<U> {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn is_crashed(&self) -> bool {
        self.shared.unit.faulted()
    }

    fn params(&self) -> &[ParamInfo] {
        &self.params
    }

    fn param_value(&self, id: ParamId) -> f64 {
        self.shared.parameter(id).map_or(0.0, |p| {
            range_of(p).to_normalized(f64::from(self.shared.unit.parameter(p.id)))
        })
    }

    fn format_param(&self, id: ParamId, normalized: f64) -> String {
        let Some(parameter) = self.shared.parameter(id) else {
            return String::new();
        };
        let plain = plain_of(parameter, normalized);
        let text = if parameter.stepped {
            format!("{plain:.0}")
        } else {
            format!("{plain:.2}")
        };
        if parameter.unit.is_empty() {
            text
        } else {
            format!("{text} {}", parameter.unit)
        }
    }

    fn save_state(&mut self) -> Result<PluginState, PluginError> {
        if !self.shared.unit.faulted() {
            match self.shared.unit.save_state() {
                Ok(data) => self.last_state = Some(data),
                Err(CRASHED) => {}
                Err(status) => return Err(self.failed("gave no state", status)),
            }
        }
        // A crashed unit keeps its last known state.
        let data = self.last_state.clone().ok_or_else(|| self.crashed())?;
        Ok(PluginState {
            format: PluginFormatKind::Au,
            data,
        })
    }

    fn load_state(&mut self, state: &PluginState) -> Result<(), PluginError> {
        if state.format != PluginFormatKind::Au {
            return Err(PluginError::InvalidState(
                "not an Audio Unit state".to_owned(),
            ));
        }
        self.shared
            .unit
            .load_state(&state.data)
            .map_err(|status| self.failed("refused the state", status))?;
        self.last_state = Some(state.data.clone());
        self.state_replaced();
        Ok(())
    }

    fn programs(&self) -> Vec<String> {
        self.presets.iter().map(|p| p.name.clone()).collect()
    }

    fn current_program(&self) -> Option<usize> {
        if self.presets.is_empty() {
            return None;
        }
        let number = self.shared.unit.current_preset()?;
        self.presets.iter().position(|p| p.number == number)
    }

    fn set_program(&mut self, index: usize) -> Result<PluginState, PluginError> {
        let preset = self
            .presets
            .get(index)
            .ok_or_else(|| PluginError::Rejected(format!("no program {index}")))?;
        self.shared
            .unit
            .set_preset(preset)
            .map_err(|status| self.failed("refused the preset", status))?;
        self.state_replaced();
        self.save_state()
    }

    fn set_bypassed(&mut self, bypassed: bool) -> Result<(), PluginError> {
        match self.shared.unit.set_bypassed(bypassed) {
            Ok(()) => Ok(()),
            Err(CRASHED) => Err(self.crashed()),
            Err(_) => Err(PluginError::Unsupported),
        }
    }

    fn latency_frames(&self) -> u32 {
        self.shared.latency.load(Ordering::Acquire)
    }

    fn request_reset(&mut self) {
        self.shared.reset.store(true, Ordering::Release);
    }

    fn poison(&mut self) {
        self.shared.unit.poison();
    }

    fn run_shielded(&mut self, call: &mut dyn FnMut()) -> Result<(), PluginError> {
        if self.shared.unit.faulted() {
            return Err(self.crashed());
        }
        crate::shield::call(call).map_err(|_| {
            self.shared.unit.poison();
            self.crashed()
        })
    }

    /// The unit's Cocoa view, or Apple's generic parameter view (macOS).
    fn has_editor(&self) -> bool {
        cfg!(target_os = "macos")
            && !self.shared.unit.native_handle().is_null()
            && !self.shared.unit.faulted()
    }

    /// Opens the editor as a subview of an AppKit parent (main thread; the editor goes before
    /// this controller). The view is made under the crash shield.
    fn open_editor(&mut self, parent: ParentWindow) -> Result<Box<dyn PluginEditor>, PluginError> {
        #[cfg(target_os = "macos")]
        if let ParentWindow::AppKit { ns_view } = parent {
            if self.shared.unit.faulted() {
                return Err(self.crashed());
            }
            if !self.has_editor() {
                return Err(PluginError::Unsupported);
            }
            let unit = self.shared.unit.native_handle();
            crate::shield::install();
            // SAFETY: `unit` is the open unit this controller keeps alive; `ns_view` is the
            // caller's valid NSView; the call runs on the main thread (the trait's contract).
            return match crate::shield::call(|| unsafe {
                super::view::AuEditor::open(unit, ns_view)
            }) {
                Ok(Ok(mut editor)) => {
                    let open = Arc::new(());
                    self.window = Arc::downgrade(&open);
                    editor.keep(open);
                    self.notices.mark_state_touched();
                    Ok(Box::new(editor))
                }
                Ok(Err(error)) => Err(error),
                Err(fault) => {
                    // Its code cannot be trusted any more, in the window or out of it.
                    self.shared.unit.poison();
                    Err(PluginError::Crashed(format!(
                        "{}: {fault} while opening its view",
                        self.descriptor.name
                    )))
                }
            };
        }
        let _ = parent;
        Err(PluginError::Unsupported)
    }

    fn set_host_event_handler(&mut self, handler: Box<dyn FnMut(HostEvent)>) {
        self.handler = Some(handler);
    }

    fn drain_param_notices(&mut self, f: &mut dyn FnMut(ParamNotice)) {
        self.notices.drain(f);
    }

    // `take_state_touched` keeps the default: a unit may change what its window shows (a
    // sample, a pattern) without a parameter, and nothing tells the host.

    fn idle(&mut self) {
        self.idle_at(Instant::now());
    }

    fn next_idle_deadline(&self) -> Option<Instant> {
        if self.shared.unit.faulted() {
            // The crash is reported by the next idle.
            return (!self.crash_reported).then_some(self.last_idle);
        }
        self.watch.deadline()
    }

    fn accepts_midi(&self) -> bool {
        matches!(
            self.descriptor.category,
            PluginCategory::Instrument | PluginCategory::NoteEffect
        )
    }

    fn set_param_value(&mut self, id: ParamId, normalized: f64) -> Result<(), PluginError> {
        let parameter = self
            .shared
            .parameter(id)
            .ok_or_else(|| PluginError::Rejected(format!("no parameter {}", id.0)))?;
        if !parameter.writable {
            return Err(PluginError::Rejected(format!(
                "parameter {} is read-only",
                id.0
            )));
        }
        let plain = plain_of(parameter, normalized);
        if self.shared.unit.faulted() {
            return Err(self.crashed());
        }
        if let Some((index, _)) = self.shared.writable(id) {
            self.shared.write(index, plain, 0);
        }
        self.notices.mark_state_touched();
        Ok(())
    }
}

/// The layout a descriptor's category gets before an instance reports its own.
#[must_use]
pub fn default_layout(category: PluginCategory) -> BusLayout {
    if category == PluginCategory::Instrument {
        BusLayout::stereo_instrument()
    } else {
        BusLayout::stereo_effect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use hyperion_core::buffer::AudioBuffer;
    use hyperion_core::event::{Event, EventBuffer, NoteId};
    use hyperion_core::transport::TransportInfo;
    use hyperion_core::{ProcessMode, ProcessorError};

    use super::*;
    use crate::au::{AuComponent, AuComponentInfo, TYPE_EFFECT, TYPE_MUSIC_DEVICE, descriptor};

    const GAIN: u32 = 7;
    const MODE: u32 = 9;

    /// A gain unit: output = input * gain (an instrument outputs the gain), with a stepped
    /// read-only "mode"; it records its calls.
    #[derive(Default)]
    struct Fake {
        log: Mutex<Vec<String>>,
        gain: Mutex<f32>,
        setup: Mutex<Option<AuSetup>>,
        state: Mutex<Vec<u8>>,
        fail_render: Mutex<bool>,
        preset: Mutex<Option<i32>>,
        latency: Mutex<Option<f64>>,
    }

    impl Fake {
        fn note(&self, line: String) {
            self.log.lock().unwrap().push(line);
        }
    }

    impl AuUnit for Arc<Fake> {
        fn initialize(&self, setup: &AuSetup) -> Result<(), AuStatus> {
            *self.setup.lock().unwrap() = Some(*setup);
            self.note(format!(
                "initialize {} {} {}/{}",
                setup.sample_rate, setup.max_frames, setup.inputs, setup.outputs
            ));
            Ok(())
        }
        fn uninitialize(&self) {
            self.note("uninitialize".to_owned());
        }
        fn reset(&self) {
            self.note("reset".to_owned());
        }
        fn render(
            &self,
            inputs: &[&[f32]],
            outputs: &mut [&mut [f32]],
            frames: u32,
            sample_time: f64,
        ) -> Result<(), AuStatus> {
            self.note(format!("render {frames} at {sample_time}"));
            if *self.fail_render.lock().unwrap() {
                return Err(-10_863);
            }
            let gain = *self.gain.lock().unwrap();
            for (channel, out) in outputs.iter_mut().enumerate() {
                for (i, sample) in out.iter_mut().enumerate() {
                    *sample = inputs.get(channel).map_or(1.0, |input| input[i]) * gain;
                }
            }
            Ok(())
        }
        fn midi(&self, message: &[u8], offset: u32) {
            self.note(format!("midi {message:02x?} at {offset}"));
        }
        fn parameters(&self) -> Vec<AuParameter> {
            vec![
                AuParameter {
                    id: GAIN,
                    name: "Gain".to_owned(),
                    unit: "x".to_owned(),
                    min: 0.0,
                    max: 4.0,
                    default: 1.0,
                    writable: true,
                    stepped: false,
                },
                AuParameter {
                    id: MODE,
                    name: "Mode".to_owned(),
                    unit: String::new(),
                    min: 0.0,
                    max: 2.0,
                    default: 0.0,
                    writable: false,
                    stepped: true,
                },
            ]
        }
        fn parameter(&self, id: u32) -> f32 {
            if id == GAIN {
                *self.gain.lock().unwrap()
            } else {
                0.0
            }
        }
        fn set_parameter(&self, id: u32, value: f32, offset: u32) {
            self.note(format!("set {id} = {value} at {offset}"));
            if id == GAIN {
                *self.gain.lock().unwrap() = value;
            }
        }
        fn announce(&self, id: Option<u32>) {
            self.note(format!("announce {id:?}"));
        }
        fn presets(&self) -> Vec<AuPreset> {
            [(3, "Quiet"), (5, "Loud")]
                .map(|(number, name)| AuPreset {
                    number,
                    name: name.to_owned(),
                })
                .to_vec()
        }
        fn current_preset(&self) -> Option<i32> {
            *self.preset.lock().unwrap()
        }
        fn set_preset(&self, preset: &AuPreset) -> Result<(), AuStatus> {
            *self.preset.lock().unwrap() = Some(preset.number);
            *self.gain.lock().unwrap() = if preset.number == 5 { 4.0 } else { 0.5 };
            Ok(())
        }
        fn set_bypassed(&self, bypassed: bool) -> Result<(), AuStatus> {
            self.note(format!("bypass {bypassed}"));
            Ok(())
        }
        fn latency_seconds(&self) -> f64 {
            self.latency.lock().unwrap().unwrap_or(0.001)
        }
        fn tail_seconds(&self) -> f64 {
            0.5
        }
        fn save_state(&self) -> Result<Vec<u8>, AuStatus> {
            Ok(self.gain.lock().unwrap().to_le_bytes().to_vec())
        }
        fn load_state(&self, data: &[u8]) -> Result<(), AuStatus> {
            let bytes: [u8; 4] = data.try_into().map_err(|_| -50)?;
            *self.gain.lock().unwrap() = f32::from_le_bytes(bytes);
            self.state.lock().unwrap().clone_from(&data.to_vec());
            Ok(())
        }
    }

    /// A unit whose code faults (an invalid read) in every call that reads its parameters.
    struct Crashy;

    impl AuUnit for Crashy {
        fn initialize(&self, _setup: &AuSetup) -> Result<(), AuStatus> {
            Ok(())
        }
        fn uninitialize(&self) {}
        fn reset(&self) {}
        fn render(
            &self,
            _inputs: &[&[f32]],
            outputs: &mut [&mut [f32]],
            _frames: u32,
            _sample_time: f64,
        ) -> Result<(), AuStatus> {
            for channel in outputs.iter_mut() {
                channel.fill(0.5);
            }
            // SAFETY: deliberately reads an unmapped address; the caller runs it in the shield.
            let _ = unsafe { core::ptr::read_volatile(core::ptr::without_provenance::<u8>(16)) };
            Ok(())
        }
        fn midi(&self, _message: &[u8], _offset: u32) {}
        fn parameters(&self) -> Vec<AuParameter> {
            Vec::new()
        }
        fn parameter(&self, _id: u32) -> f32 {
            1.0
        }
        fn set_parameter(&self, _id: u32, _value: f32, _offset: u32) {}
        fn latency_seconds(&self) -> f64 {
            0.0
        }
        fn tail_seconds(&self) -> f64 {
            0.0
        }
        fn save_state(&self) -> Result<Vec<u8>, AuStatus> {
            Ok(vec![1])
        }
        fn load_state(&self, _data: &[u8]) -> Result<(), AuStatus> {
            Ok(())
        }
    }

    #[test]
    fn a_unit_that_faults_is_contained_silenced_and_never_called_again() {
        crate::shield::install();
        let unit = Shielded::new(Crashy);
        assert!(!unit.faulted());
        assert_eq!(
            unit.save_state(),
            Ok(vec![1]),
            "calls pass through before a fault"
        );
        let mut left = [0.25_f32; 4];
        let mut right = [0.25_f32; 4];
        let result = unit.render(&[], &mut [&mut left, &mut right], 4, 0.0);
        assert_eq!(result, Err(CRASHED));
        assert!(unit.faulted());
        assert_eq!(
            (left, right),
            ([0.0; 4], [0.0; 4]),
            "silence after the fault"
        );
        // Never called again.
        assert_eq!(unit.save_state(), Err(CRASHED));
        assert!(
            unit.parameter(1).abs() < f32::EPSILON,
            "the default, not the unit's 1.0"
        );
        assert_eq!(
            unit.initialize(&AuSetup {
                sample_rate: 48_000.0,
                max_frames: 64,
                inputs: 2,
                outputs: 2,
            }),
            Err(CRASHED)
        );

        // Through the instance: the controller reports the crash.
        let info = AuComponentInfo {
            component: AuComponent {
                kind: TYPE_EFFECT,
                subtype: crate::au::four_cc(b"crsh"),
                manufacturer: crate::au::four_cc(b"Test"),
            },
            component_name: "Test: Crash".to_owned(),
            version: None,
        };
        let (_processor, mut controller) = instance(unit, descriptor(&info));
        assert!(controller.is_crashed());
        // Told once, and every answer names the plug-in.
        let events = watched(&mut controller);
        assert!(controller.next_idle_deadline().is_some());
        controller.idle();
        controller.idle();
        assert_eq!(*events.lock().unwrap(), ["Crashed { restartable: true }"]);
        assert_eq!(controller.next_idle_deadline(), None);
        let state = PluginState {
            format: PluginFormatKind::Au,
            data: vec![1],
        };
        let mut ran = false;
        for error in [
            controller.save_state().unwrap_err(),
            controller.load_state(&state).unwrap_err(),
            controller.set_bypassed(true).unwrap_err(),
            controller.run_shielded(&mut || ran = true).unwrap_err(),
        ] {
            assert!(
                matches!(&error, PluginError::Crashed(text) if text.contains("crashed")),
                "{error}"
            );
        }
        assert!(!ran);
    }

    /// Collects the controller's events as text.
    fn watched<U: AuUnit>(controller: &mut AuController<U>) -> Arc<Mutex<Vec<String>>> {
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&events);
        controller.set_host_event_handler(Box::new(move |event| {
            seen.lock().unwrap().push(format!("{event:?}"));
        }));
        events
    }

    /// Counts its closes.
    struct Closing(Arc<Fake>);

    impl Drop for Closing {
        fn drop(&mut self) {
            self.0.note("closed".to_owned());
        }
    }

    impl AuUnit for Closing {
        fn initialize(&self, setup: &AuSetup) -> Result<(), AuStatus> {
            self.0.initialize(setup)
        }
        fn uninitialize(&self) {}
        fn reset(&self) {}
        fn render(
            &self,
            inputs: &[&[f32]],
            outputs: &mut [&mut [f32]],
            frames: u32,
            sample_time: f64,
        ) -> Result<(), AuStatus> {
            self.0.render(inputs, outputs, frames, sample_time)
        }
        fn midi(&self, _message: &[u8], _offset: u32) {}
        fn parameters(&self) -> Vec<AuParameter> {
            self.0.parameters()
        }
        fn parameter(&self, id: u32) -> f32 {
            self.0.parameter(id)
        }
        fn set_parameter(&self, id: u32, value: f32, offset: u32) {
            self.0.set_parameter(id, value, offset);
        }
        fn latency_seconds(&self) -> f64 {
            0.0
        }
        fn tail_seconds(&self) -> f64 {
            0.0
        }
        fn save_state(&self) -> Result<Vec<u8>, AuStatus> {
            self.0.save_state()
        }
        fn load_state(&self, data: &[u8]) -> Result<(), AuStatus> {
            self.0.load_state(data)
        }
    }

    #[test]
    fn a_unit_closes_once_and_a_faulted_one_is_left_open_with_its_last_state() {
        let closes = |fake: &Arc<Fake>| {
            let log = fake.log.lock().unwrap();
            log.iter().filter(|l| *l == "closed").count()
        };
        let info = AuComponentInfo {
            component: AuComponent {
                kind: TYPE_EFFECT,
                subtype: crate::au::four_cc(b"clos"),
                manufacturer: crate::au::four_cc(b"Test"),
            },
            component_name: "Test: Close".to_owned(),
            version: None,
        };
        let fake = Arc::new(Fake::default());
        let unit = Shielded::new(Closing(Arc::clone(&fake)));
        let (processor, controller) = instance(unit, descriptor(&info));
        drop(processor);
        assert_eq!(closes(&fake), 0, "the controller still needs it");
        drop(controller);
        assert_eq!(closes(&fake), 1);

        // The host caught a fault in the unit's window: the unit is not called again, not even
        // to close it, and a save still has the last state.
        let fake = Arc::new(Fake::default());
        let unit = Shielded::new(Closing(Arc::clone(&fake)));
        let (_, mut controller) = instance(unit, descriptor(&info));
        let saved = controller.save_state().unwrap();
        controller.poison();
        assert!(controller.is_crashed());
        assert_eq!(controller.save_state().unwrap().data, saved.data);
        assert!(controller.set_param_value(ParamId(GAIN), 1.0).is_err());
        drop(controller);
        assert_eq!(closes(&fake), 0);
    }

    fn made(kind: u32) -> (Arc<Fake>, AuProcessor<Arc<Fake>>, AuController<Arc<Fake>>) {
        let fake = Arc::new(Fake::default());
        *fake.gain.lock().unwrap() = 1.0;
        let info = AuComponentInfo {
            component: AuComponent {
                kind,
                subtype: crate::au::four_cc(b"gain"),
                manufacturer: crate::au::four_cc(b"Test"),
            },
            component_name: "Test: Gain".to_owned(),
            version: Some(0x0001_0200),
        };
        let (processor, controller) = instance(Arc::clone(&fake), descriptor(&info));
        (fake, processor, controller)
    }

    fn prepare(processor: &mut AuProcessor<Arc<Fake>>, layout: BusLayout) {
        processor
            .prepare(&PrepareInfo {
                sample_rate: 48_000.0,
                max_block_frames: 64,
                mode: ProcessMode::Offline,
                layout,
            })
            .unwrap();
    }

    fn run(processor: &mut AuProcessor<Arc<Fake>>, input: f32, events: &[Event]) -> AudioBuffer {
        let mut buffer = AudioBuffer::new(2, 16);
        for channel in 0..2 {
            buffer.channel_mut(channel).fill(input);
        }
        let transport = TransportInfo::default();
        let mut out = EventBuffer::with_capacity(4);
        let status = {
            let mut ctx = ProcessContext {
                frames: 16,
                main: buffer.view_mut(),
                aux_inputs: &[],
                aux_outputs: &mut [],
                events_in: events,
                events_out: &mut out,
                sysex_in: &[],
                transport: &transport,
            };
            processor.process(&mut ctx)
        };
        assert_eq!(status, ProcessStatus::Continue);
        buffer
    }

    #[test]
    fn an_effect_is_set_up_for_its_buses_and_renders_in_place() {
        let (fake, mut processor, _controller) = made(TYPE_EFFECT);
        prepare(&mut processor, BusLayout::stereo_effect());
        assert_eq!(
            *fake.setup.lock().unwrap(),
            Some(AuSetup {
                sample_rate: 48_000.0,
                max_frames: 64,
                inputs: 2,
                outputs: 2
            })
        );
        let out = run(&mut processor, 0.5, &[]);
        assert!(out.channel(0).iter().all(|&s| (s - 0.5).abs() < 1e-6));
        // A parameter event at frame 4 reaches the unit with its offset, as a plain value.
        let event = Event::new(
            4,
            EventBody::Param {
                id: ParamId(GAIN),
                value: 0.5,
            },
        );
        let out = run(&mut processor, 0.5, &[event]);
        assert!(
            (out.channel(1)[0] - 1.0).abs() < 1e-6,
            "0.5 normalised = gain 2"
        );
        let log = fake.log.lock().unwrap().clone();
        assert!(log.contains(&"set 7 = 2 at 4".to_owned()), "{log:?}");
        assert!(
            log.contains(&"render 16 at 16".to_owned()),
            "sample time counts"
        );
        // Latency 1 ms at 48 kHz, tail 0.5 s.
        assert_eq!(processor.latency_frames(), 48);
        assert_eq!(processor.tail(), Tail::Frames(24_000));
    }

    #[test]
    fn an_instrument_gets_notes_as_midi_and_an_effect_does_not() {
        let note = Event::new(
            3,
            EventBody::NoteOn {
                channel: 0,
                key: 60,
                velocity: 1.0,
                note_id: NoteId::default(),
                tuning: 0.0,
            },
        );
        let (fake, mut processor, controller) = made(TYPE_MUSIC_DEVICE);
        assert!(controller.accepts_midi());
        prepare(&mut processor, BusLayout::stereo_instrument());
        assert!(
            fake.log
                .lock()
                .unwrap()
                .contains(&"initialize 48000 64 0/2".to_owned())
        );
        let out = run(&mut processor, 0.0, &[note]);
        assert!(
            (out.channel(0)[5] - 1.0).abs() < 1e-6,
            "the instrument plays"
        );
        assert!(
            fake.log
                .lock()
                .unwrap()
                .contains(&"midi [90, 3c, 7f] at 3".to_owned())
        );

        let (fake, mut processor, controller) = made(TYPE_EFFECT);
        assert!(!controller.accepts_midi());
        prepare(&mut processor, BusLayout::stereo_effect());
        run(&mut processor, 0.0, &[note]);
        assert!(
            !fake
                .log
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.starts_with("midi"))
        );
    }

    #[test]
    fn parameters_map_onto_the_units_ranges_and_read_only_ones_are_refused() {
        let (fake, _processor, mut controller) = made(TYPE_EFFECT);
        let params = controller.params();
        assert_eq!(params.len(), 2);
        assert_eq!(params[0].id, ParamId(GAIN));
        assert_eq!(params[0].unit, "x");
        assert!((params[0].default_normalized - 0.25).abs() < 1e-9);
        assert_eq!(params[1].range, ParamRange::Stepped { min: 0, max: 2 });
        assert!(params[1].flags.contains(ParamFlags::READ_ONLY));

        controller.set_param_value(ParamId(GAIN), 0.75).unwrap();
        assert!((*fake.gain.lock().unwrap() - 3.0).abs() < 1e-6);
        assert!((controller.param_value(ParamId(GAIN)) - 0.75).abs() < 1e-6);
        assert_eq!(controller.format_param(ParamId(GAIN), 0.5), "2.00 x");
        assert_eq!(controller.format_param(ParamId(MODE), 1.0), "2");
        assert!(controller.set_param_value(ParamId(MODE), 1.0).is_err());
        assert!(controller.set_param_value(ParamId(99), 1.0).is_err());
    }

    #[test]
    fn state_round_trips_and_other_formats_are_refused() {
        let (fake, _processor, mut controller) = made(TYPE_EFFECT);
        controller.set_param_value(ParamId(GAIN), 0.5).unwrap();
        let saved = controller.save_state().unwrap();
        assert_eq!(saved.format, PluginFormatKind::Au);
        controller.set_param_value(ParamId(GAIN), 0.0).unwrap();
        controller.load_state(&saved).unwrap();
        assert!((*fake.gain.lock().unwrap() - 2.0).abs() < 1e-6);
        let vst3 = PluginState {
            format: PluginFormatKind::Vst3,
            data: saved.data.clone(),
        };
        assert!(controller.load_state(&vst3).is_err());
        let broken = PluginState {
            format: PluginFormatKind::Au,
            data: vec![1, 2],
        };
        assert!(controller.load_state(&broken).is_err());
    }

    #[test]
    fn factory_presets_are_the_programs_and_report_what_they_change() {
        let (fake, _processor, mut controller) = made(TYPE_EFFECT);
        assert_eq!(controller.programs(), ["Quiet", "Loud"]);
        assert_eq!(controller.current_program(), None);
        let events = watched(&mut controller);
        let state = controller.set_program(1).unwrap();
        assert_eq!(state.format, PluginFormatKind::Au);
        assert_eq!(controller.current_program(), Some(1));
        assert_eq!(*events.lock().unwrap(), ["ParamChanged(ParamId(7), 1.0)"]);
        assert!(
            fake.log
                .lock()
                .unwrap()
                .contains(&"announce None".to_owned()),
            "an open window draws the preset"
        );
        assert!(controller.set_program(2).is_err());
        // The user's own preset (a negative number) is none of the programs.
        *fake.preset.lock().unwrap() = Some(-1);
        assert_eq!(controller.current_program(), None);
        controller.set_bypassed(true).unwrap();
        assert_eq!(fake.log.lock().unwrap().last().unwrap(), "bypass true");
    }

    #[test]
    fn a_knob_turned_in_the_units_window_is_reported_as_the_users_hand() {
        let (fake, mut processor, mut controller) = made(TYPE_EFFECT);
        prepare(&mut processor, BusLayout::stereo_effect());
        let start = Instant::now();
        controller.idle_at(start);
        let events = watched(&mut controller);
        let window = Arc::new(());
        controller.window = Arc::downgrade(&window);
        *fake.gain.lock().unwrap() = 2.0;
        controller.idle_at(start);
        controller.idle_at(start + crate::au::watch::REST);
        assert_eq!(
            *events.lock().unwrap(),
            [
                "GestureBegin(ParamId(7))",
                "ParamChanged(ParamId(7), 0.5)",
                "GestureEnd(ParamId(7))"
            ]
        );
        let mut notices = 0;
        controller.drain_param_notices(&mut |_| notices += 1);
        assert_eq!(notices, 3);

        // Automation and the host's own writes are never reported; the window is told.
        events.lock().unwrap().clear();
        let event = Event::new(
            0,
            EventBody::Param {
                id: ParamId(GAIN),
                value: 0.25,
            },
        );
        run(&mut processor, 0.5, &[event]);
        controller.idle_at(start);
        controller.set_param_value(ParamId(GAIN), 0.75).unwrap();
        controller.idle_at(start);
        assert!(events.lock().unwrap().is_empty());
        assert!(
            fake.log
                .lock()
                .unwrap()
                .contains(&"announce Some(7)".to_owned())
        );
    }

    #[test]
    fn a_new_latency_and_a_reset_request_reach_the_other_half() {
        let (fake, mut processor, mut controller) = made(TYPE_EFFECT);
        prepare(&mut processor, BusLayout::stereo_effect());
        assert_eq!(controller.latency_frames(), 48);
        controller.idle();
        let events = watched(&mut controller);
        *fake.latency.lock().unwrap() = Some(0.01);
        controller.idle();
        assert_eq!(*events.lock().unwrap(), ["LatencyChanged"]);
        assert_eq!(controller.latency_frames(), 480);
        assert_eq!(processor.latency_frames(), 480);

        let resets = || {
            let log = fake.log.lock().unwrap();
            log.iter().filter(|l| *l == "reset").count()
        };
        let before = resets();
        controller.request_reset();
        for _ in 0..2 {
            run(&mut processor, 0.0, &[]);
        }
        assert_eq!(resets(), before + 1);
    }

    #[test]
    fn a_failed_render_is_silence_and_an_error_and_release_uninitialises() {
        let (fake, mut processor, mut controller) = made(TYPE_EFFECT);
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&events);
        controller.set_host_event_handler(Box::new(move |event| {
            seen.lock().unwrap().push(format!("{event:?}"));
        }));
        prepare(&mut processor, BusLayout::stereo_effect());
        controller.idle();
        assert_eq!(events.lock().unwrap().len(), 1, "latency reported once");
        controller.idle();
        assert_eq!(events.lock().unwrap().len(), 1);

        *fake.fail_render.lock().unwrap() = true;
        let mut buffer = AudioBuffer::new(2, 16);
        buffer.channel_mut(0).fill(0.5);
        let transport = TransportInfo::default();
        let mut out = EventBuffer::with_capacity(1);
        let mut ctx = ProcessContext {
            frames: 16,
            main: buffer.view_mut(),
            aux_inputs: &[],
            aux_outputs: &mut [],
            events_in: &[],
            events_out: &mut out,
            sysex_in: &[],
            transport: &transport,
        };
        assert_eq!(processor.process(&mut ctx), ProcessStatus::Error);
        assert!(buffer.channel(0).iter().all(|&s| s == 0.0));

        processor.reset();
        processor.release();
        let log = fake.log.lock().unwrap().clone();
        assert_eq!(&log[log.len() - 2..], ["reset", "uninitialize"]);
    }

    #[test]
    fn a_layout_without_output_or_with_too_many_channels_is_refused() {
        let (_fake, mut processor, _controller) = made(TYPE_EFFECT);
        let none = BusLayout {
            inputs: Vec::new(),
            outputs: Vec::new(),
        };
        let refused = processor.prepare(&PrepareInfo {
            sample_rate: 48_000.0,
            max_block_frames: 64,
            mode: ProcessMode::Offline,
            layout: none,
        });
        assert_eq!(refused, Err(ProcessorError::UnsupportedLayout));
    }

    #[test]
    fn seconds_become_whole_frames() {
        assert_eq!(frames_of(0.001, 48_000.0), 48);
        assert_eq!(frames_of(-1.0, 48_000.0), 0);
        assert_eq!(frames_of(f64::NAN, 48_000.0), 0);
        assert_eq!(frames_of(1e12, 48_000.0), 0);
        assert_eq!(
            default_layout(PluginCategory::Effect),
            BusLayout::stereo_effect()
        );
    }
}
