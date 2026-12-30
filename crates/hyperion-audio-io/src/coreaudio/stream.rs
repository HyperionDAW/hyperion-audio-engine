//! [`CoreAudioStream`]: one `AudioDeviceIOProc` per device, property listeners per device.
//!
//! The per-cycle work is in `cycle` (platform independent); this module creates the IOProc ids,
//! hands the HAL's buffer lists to the cycle and maps HAL notifications to stream events.

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::ptr::NonNull;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use hyperion_rt::{DenormalGuard, HostTime};
use objc2_core_audio::{
    AudioDeviceCreateIOProcID, AudioDeviceDestroyIOProcID, AudioDeviceIOProcID, AudioDeviceStart,
    AudioDeviceStop, AudioObjectAddPropertyListener, AudioObjectID, AudioObjectPropertyAddress,
    AudioObjectPropertySelector, AudioObjectRemovePropertyListener, kAudioDeviceProcessorOverload,
    kAudioDevicePropertyBufferFrameSize, kAudioDevicePropertyDeviceIsAlive,
    kAudioDevicePropertyLatency, kAudioDevicePropertyNominalSampleRate,
    kAudioDevicePropertySafetyOffset, kAudioDevicePropertyStreams, kAudioObjectPropertyScopeGlobal,
    kAudioStreamPropertyLatency, kAudioStreamPropertyVirtualFormat,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, AudioTimeStamp, AudioTimeStampFlags,
};

use super::OpenRequest;
use super::bridge::bridge;
use super::cycle::{
    Cycle, CycleTime, DeviceInput, DeviceOutput, Gate, Role, Runner, StreamShared, frames_in,
};
use super::listeners::Listeners;
use super::model::{self, HalLatency};
use super::sys::{PlainData, address, check, find_device, get, get_array, scope, set};
use crate::events::{EventDispatcher, EventHub, RtFlag};
use crate::{
    AudioCallback, AudioIoError, AudioStream, BackendKind, StreamEventHandler, StreamInfo,
};

/// How long opening waits for an asynchronous nominal rate change.
const RATE_CHANGE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long `stop` waits for the last IOProc call to return.
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// Device properties a stream listens to.
const DEVICE_WATCHED: [AudioObjectPropertySelector; 4] = [
    kAudioDevicePropertyDeviceIsAlive,
    kAudioDeviceProcessorOverload,
    kAudioDevicePropertyNominalSampleRate,
    kAudioDevicePropertyBufferFrameSize,
];

impl PlainData for AudioStreamBasicDescription {
    const ZERO: Self = Self {
        mSampleRate: 0.0,
        mFormatID: 0,
        mFormatFlags: 0,
        mBytesPerPacket: 0,
        mFramesPerPacket: 0,
        mBytesPerFrame: 0,
        mChannelsPerFrame: 0,
        mBitsPerChannel: 0,
        mReserved: 0,
    };
}

/// Refuses a device whose streams in one scope do not run 32-bit float.
fn require_float(device: AudioObjectID, input: bool) -> Result<(), AudioIoError> {
    let streams = get_array::<u32>(device, address(kAudioDevicePropertyStreams, scope(input)))?;
    for stream in streams {
        let format = get::<AudioStreamBasicDescription>(
            stream,
            address(
                kAudioStreamPropertyVirtualFormat,
                kAudioObjectPropertyScopeGlobal,
            ),
        )?;
        if !model::is_float32(
            format.mFormatID,
            format.mFormatFlags,
            format.mBitsPerChannel,
        ) {
            return Err(AudioIoError::InvalidConfig(format!(
                "the device's {} stream is not 32-bit float (format {}, {} bits)",
                if input { "input" } else { "output" },
                model::status_text(i32::from_be_bytes(format.mFormatID.to_be_bytes())),
                format.mBitsPerChannel
            )));
        }
    }
    Ok(())
}

/// Sets the nominal rate and buffer frame size, waiting for an asynchronous rate change. Not
/// real-time safe.
fn configure(device: AudioObjectID, rate: u32, frames: u32) -> Result<(), AudioIoError> {
    let global = kAudioObjectPropertyScopeGlobal;
    let rate_address = address(kAudioDevicePropertyNominalSampleRate, global);
    let current = |device| get::<f64>(device, rate_address).map(model::whole);
    if current(device)? != rate {
        set(device, rate_address, f64::from(rate))?;
        let start = Instant::now();
        while current(device)? != rate && start.elapsed() < RATE_CHANGE_TIMEOUT {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    if frames > 0 {
        set(
            device,
            address(kAudioDevicePropertyBufferFrameSize, global),
            frames,
        )?;
    }
    Ok(())
}

/// The rate and buffer frame size the device runs at.
fn running_format(device: AudioObjectID) -> Result<(u32, u32), AudioIoError> {
    let global = kAudioObjectPropertyScopeGlobal;
    let rate = get::<f64>(
        device,
        address(kAudioDevicePropertyNominalSampleRate, global),
    )?;
    let frames = get::<u32>(device, address(kAudioDevicePropertyBufferFrameSize, global))?;
    Ok((model::whole(rate), frames))
}

/// Where one direction's latency is read from.
#[derive(Debug, Clone, Copy)]
struct LatencySource {
    device: AudioObjectID,
    input: bool,
    /// Buffer (stream) carrying the first active channel.
    first_buffer: Option<u16>,
    frames: u32,
    /// Frames the stream adds on top (the FIFO between two devices).
    extra: u32,
}

impl LatencySource {
    fn read(&self) -> u32 {
        let s = scope(self.input);
        let device = get::<u32>(self.device, address(kAudioDevicePropertyLatency, s)).unwrap_or(0);
        let safety_offset =
            get::<u32>(self.device, address(kAudioDevicePropertySafetyOffset, s)).unwrap_or(0);
        let stream = self
            .first_buffer
            .and_then(|buffer| {
                get_array::<u32>(self.device, address(kAudioDevicePropertyStreams, s))
                    .ok()?
                    .get(usize::from(buffer))
                    .copied()
            })
            .and_then(|stream| {
                get::<u32>(
                    stream,
                    address(kAudioStreamPropertyLatency, kAudioObjectPropertyScopeGlobal),
                )
                .ok()
            })
            .unwrap_or(0);
        HalLatency {
            device,
            safety_offset,
            stream,
        }
        .total(self.frames)
        .saturating_add(self.extra)
    }
}

/// What the IOProc gets as client data.
struct ProcContext {
    gate: Gate,
    shared: Arc<StreamShared>,
    /// Take the cycle's frame count and time stamp from the output side.
    output_side: bool,
    cycle: UnsafeCell<Cycle>,
}

// SAFETY: `cycle` is only touched by the IOProc, which the HAL calls from one IO thread at a time
// per IOProc id, and only inside a gate pass; the stream's own threads use the atomics in `gate`
// and `shared` only.
unsafe impl Sync for ProcContext {}

/// One IOProc id on one device.
struct DeviceProc {
    device: AudioObjectID,
    id: AudioDeviceIOProcID,
    context: Arc<ProcContext>,
}

impl DeviceProc {
    fn create(device: AudioObjectID, context: ProcContext) -> Result<Self, AudioIoError> {
        let context = Arc::new(context);
        let mut id: AudioDeviceIOProcID = None;
        // SAFETY: `io_proc` has the `AudioDeviceIOProc` signature; its client data is `context`,
        // which this value keeps alive until after `AudioDeviceDestroyIOProcID` in `drop`.
        let status = unsafe {
            AudioDeviceCreateIOProcID(
                device,
                Some(io_proc),
                Arc::as_ptr(&context).cast_mut().cast(),
                NonNull::from(&mut id),
            )
        };
        check(status, "AudioDeviceCreateIOProcID")?;
        Ok(Self {
            device,
            id,
            context,
        })
    }

    fn start(&self) -> Result<(), AudioIoError> {
        self.context.gate.open();
        // SAFETY: `id` was created on `device` and is destroyed only in `drop`.
        let status = unsafe { AudioDeviceStart(self.device, self.id) };
        if status != 0 {
            self.context.gate.close();
        }
        check(status, "AudioDeviceStart")
    }

    /// Stops the IOProc and waits until its last call returned.
    fn stop(&self) -> Result<(), AudioIoError> {
        self.context.gate.close();
        // SAFETY: as in `start`.
        let status = unsafe { AudioDeviceStop(self.device, self.id) };
        if !self.context.gate.wait_idle(STOP_TIMEOUT) {
            return Err(AudioIoError::Backend {
                code: -1,
                message: "the Core Audio IOProc did not return in time".into(),
            });
        }
        check(status, "AudioDeviceStop")
    }
}

impl Drop for DeviceProc {
    fn drop(&mut self) {
        self.context.gate.close();
        // SAFETY: as in `start`.
        let _ = unsafe { AudioDeviceStop(self.device, self.id) };
        // A call still inside after the timeout keeps `context` alive for good (leaked), so
        // freeing this value never pulls it from under the call.
        let _ = self
            .context
            .gate
            .settle_or_keep(&self.context, STOP_TIMEOUT);
        // SAFETY: `id` was created on `device`; after this no IOProc call starts. The last
        // call left the gate, or `context` was kept alive above for one that did not.
        let _ = unsafe { AudioDeviceDestroyIOProcID(self.device, self.id) };
    }
}

/// What a device listener gets as client data.
#[derive(Debug)]
struct WatchContext {
    shared: Arc<StreamShared>,
    /// Rate and buffer frame size the stream runs at on this device.
    rate: u32,
    frames: u32,
    /// The device carries the stream's input / output.
    input: bool,
    output: bool,
}

impl WatchContext {
    /// A property of `device` changed. Runs on a HAL notification thread.
    #[allow(non_upper_case_globals)] // the HAL's selector names in patterns
    fn changed(&self, device: AudioObjectID, selector: AudioObjectPropertySelector) {
        let global = kAudioObjectPropertyScopeGlobal;
        let hub = &self.shared.hub;
        match selector {
            kAudioDevicePropertyDeviceIsAlive => {
                let alive = get::<u32>(device, address(selector, global)).is_ok_and(|a| a != 0);
                if !alive {
                    self.shared.invalidated.store(true, Ordering::Release);
                    hub.rt_flag(RtFlag::DeviceLost);
                }
            }
            kAudioDeviceProcessorOverload => self.shared.xrun(self.input, self.output),
            kAudioDevicePropertyNominalSampleRate => {
                let rate = get::<f64>(device, address(selector, global)).map_or(0, model::whole);
                if rate != 0 && rate != self.rate {
                    hub.rt_sample_rate_changed(rate);
                }
            }
            kAudioDevicePropertyBufferFrameSize => {
                let frames = get::<u32>(device, address(selector, global)).unwrap_or(0);
                if frames != 0 && frames != self.frames {
                    hub.rt_buffer_size_changed(frames);
                }
            }
            _ => {}
        }
    }
}

/// Device listener data by key: the HAL holds the key, never a pointer to the data, so a
/// listener call still running after `drop` removed the listeners cannot reach freed memory.
static DEVICE_WATCHES: Listeners<WatchContext> = Listeners::new();

/// The listeners of one device.
struct DeviceWatch {
    device: AudioObjectID,
    /// The `DEVICE_WATCHES` key of the context, the listeners' client data.
    key: usize,
    registered: Vec<AudioObjectPropertySelector>,
}

impl DeviceWatch {
    fn start(device: AudioObjectID, context: WatchContext) -> Result<Self, AudioIoError> {
        let mut watch = Self {
            device,
            key: DEVICE_WATCHES.register(Arc::new(context)),
            registered: Vec::new(),
        };
        for selector in DEVICE_WATCHED {
            let address = address(selector, kAudioObjectPropertyScopeGlobal);
            // SAFETY: the client data is a key, not a pointer; the listener looks it up.
            let status = unsafe {
                AudioObjectAddPropertyListener(
                    device,
                    NonNull::from(&address),
                    Some(device_listener),
                    key_data(watch.key),
                )
            };
            check(status, "AudioObjectAddPropertyListener")?;
            watch.registered.push(selector);
        }
        Ok(watch)
    }
}

impl Drop for DeviceWatch {
    fn drop(&mut self) {
        for &selector in &self.registered {
            let address = address(selector, kAudioObjectPropertyScopeGlobal);
            // SAFETY: removes the listener `start` added with the same address, procedure and
            // client data.
            let _ = unsafe {
                AudioObjectRemovePropertyListener(
                    self.device,
                    NonNull::from(&address),
                    Some(device_listener),
                    key_data(self.key),
                )
            };
        }
        // A call still running keeps its own clone; later ones find nothing.
        drop(DEVICE_WATCHES.unregister(self.key));
    }
}

/// A listener key as the HAL's client data pointer (never dereferenced).
pub(super) fn key_data(key: usize) -> *mut c_void {
    core::ptr::without_provenance_mut(key)
}

/// A Core Audio stream. Dropping it stops the IOProcs, removes the listeners and destroys the
/// IOProc ids.
pub(crate) struct CoreAudioStream {
    info: StreamInfo,
    shared: Arc<StreamShared>,
    running: bool,
    latency_in: Option<LatencySource>,
    latency_out: Option<LatencySource>,
    // Drop order: listeners, then IOProcs, then the event dispatcher (delivers what is left).
    _watches: Vec<DeviceWatch>,
    /// The IOProc that runs the callback first, the feeder of a two-device stream second.
    procs: Vec<DeviceProc>,
    _events: EventDispatcher,
}

impl core::fmt::Debug for CoreAudioStream {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CoreAudioStream")
            .field("info", &self.info)
            .field("running", &self.running)
            .field(
                "devices",
                &self.procs.iter().map(|p| p.device).collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

impl CoreAudioStream {
    /// Opens `request`: configures the device(s), creates the IOProc ids and listeners. Stopped.
    pub(crate) fn open(
        request: &OpenRequest<'_>,
        callback: Box<dyn AudioCallback>,
        events: StreamEventHandler,
    ) -> Result<Self, AudioIoError> {
        let plan = &request.plan;
        let input = request.input.map(|d| find_device(&d.uid)).transpose()?;
        let output = request.output.map(|d| find_device(&d.uid)).transpose()?;
        let Some(lead) = output.or(input) else {
            return Err(AudioIoError::InvalidConfig(
                "no device with active channels".into(),
            ));
        };
        // The input device of a two-device stream.
        let feeder = input.filter(|&i| i != lead);
        if let Some(device) = input {
            require_float(device, true)?;
        }
        if let Some(device) = output {
            require_float(device, false)?;
        }
        for device in [Some(lead), feeder].into_iter().flatten() {
            configure(device, plan.sample_rate, plan.buffer_frames)?;
        }
        let (rate, frames) = running_format(lead)?;
        if rate == 0 {
            return Err(AudioIoError::InvalidConfig(
                "the device reports no sample rate".into(),
            ));
        }
        let feeder_frames = match feeder {
            Some(device) => {
                let (feeder_rate, feeder_frames) = running_format(device)?;
                if feeder_rate != rate {
                    return Err(AudioIoError::InvalidConfig(format!(
                        "the input device runs at {feeder_rate} Hz, the output device at {rate} Hz"
                    )));
                }
                feeder_frames
            }
            None => frames,
        };
        let capacity = |frames: u32| frames.max(plan.buffer_frames).max(1) as usize;
        let (prime, fifo) = model::bridge_frames(feeder_frames, frames);

        let hub = Arc::new(EventHub::default());
        let shared = Arc::new(StreamShared {
            hub: Arc::clone(&hub),
            ..StreamShared::default()
        });
        let dispatcher = EventDispatcher::spawn(hub, events)?;
        let inputs = plan.inputs.len();
        let outputs = plan.outputs.len();
        let context = |cycle: Cycle, output_side: bool| ProcContext {
            gate: Gate::default(),
            shared: Arc::clone(&shared),
            output_side,
            cycle: UnsafeCell::new(cycle),
        };
        let mut procs = Vec::new();
        match feeder {
            None => {
                let runner = Runner::new(callback, None, outputs, capacity(frames), rate);
                let cycle = Cycle::new(
                    plan.inputs.clone(),
                    plan.outputs.clone(),
                    inputs,
                    capacity(frames),
                    Role::Run(Box::new(runner)),
                    Arc::clone(&shared),
                );
                procs.push(DeviceProc::create(lead, context(cycle, output.is_some()))?);
            }
            Some(device) => {
                let (writer, reader) = bridge(inputs, fifo, prime);
                let runner = Runner::new(callback, Some(reader), outputs, capacity(frames), rate);
                let player = Cycle::new(
                    Vec::new(),
                    plan.outputs.clone(),
                    inputs,
                    capacity(frames),
                    Role::Run(Box::new(runner)),
                    Arc::clone(&shared),
                );
                procs.push(DeviceProc::create(lead, context(player, true))?);
                let feed = Cycle::new(
                    plan.inputs.clone(),
                    Vec::new(),
                    inputs,
                    capacity(feeder_frames),
                    Role::Feed(writer),
                    Arc::clone(&shared),
                );
                procs.push(DeviceProc::create(device, context(feed, false))?);
            }
        }

        let mut watches = vec![DeviceWatch::start(
            lead,
            WatchContext {
                shared: Arc::clone(&shared),
                rate,
                frames,
                input: input == Some(lead),
                output: output.is_some(),
            },
        )?];
        if let Some(device) = feeder {
            watches.push(DeviceWatch::start(
                device,
                WatchContext {
                    shared: Arc::clone(&shared),
                    rate,
                    frames: feeder_frames,
                    input: true,
                    output: false,
                },
            )?);
        }

        let latency_in = input.map(|device| LatencySource {
            device,
            input: true,
            first_buffer: plan.inputs.first().map(|slot| slot.buffer),
            frames: if feeder.is_some() {
                feeder_frames
            } else {
                frames
            },
            extra: if feeder.is_some() {
                u32::try_from(prime).unwrap_or(u32::MAX)
            } else {
                0
            },
        });
        let latency_out = output.map(|device| LatencySource {
            device,
            input: false,
            first_buffer: plan.outputs.first().map(|slot| slot.buffer),
            frames,
            extra: 0,
        });
        let info = StreamInfo {
            backend: BackendKind::CoreAudio,
            sample_rate: rate,
            buffer_frames: frames,
            input_channels: if input.is_some() {
                request.config.input_channels.clone()
            } else {
                Vec::new()
            },
            output_channels: if output.is_some() {
                request.config.output_channels.clone()
            } else {
                Vec::new()
            },
            input_latency_frames: latency_in.map_or(0, |l| l.read()),
            output_latency_frames: latency_out.map_or(0, |l| l.read()),
        };
        Ok(Self {
            info,
            shared,
            running: false,
            latency_in,
            latency_out,
            _watches: watches,
            procs,
            _events: dispatcher,
        })
    }
}

impl AudioStream for CoreAudioStream {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn start(&mut self) -> Result<(), AudioIoError> {
        if self.shared.invalidated.load(Ordering::Acquire) {
            return Err(AudioIoError::StreamInvalidated);
        }
        if self.running {
            return Ok(());
        }
        for (started, proc) in self.procs.iter().enumerate() {
            if let Err(err) = proc.start() {
                for earlier in &self.procs[..started] {
                    let _ = earlier.stop();
                }
                return Err(err);
            }
        }
        self.running = true;
        Ok(())
    }

    fn stop(&mut self) -> Result<(), AudioIoError> {
        let mut result = Ok(());
        for proc in &self.procs {
            if let Err(err) = proc.stop()
                && result.is_ok()
            {
                result = Err(err);
            }
        }
        self.running = false;
        result
    }

    fn is_running(&self) -> bool {
        self.running && !self.shared.invalidated.load(Ordering::Acquire)
    }

    fn dsp_load(&self) -> f32 {
        self.shared.load.load(Ordering::Acquire)
    }

    fn xrun_count(&self) -> Option<u64> {
        Some(self.shared.xruns.load(Ordering::Acquire))
    }

    fn refresh_info(&mut self) -> Result<(), AudioIoError> {
        if let Some(source) = self.latency_in {
            self.info.input_latency_frames = source.read();
        }
        if let Some(source) = self.latency_out {
            self.info.output_latency_frames = source.read();
        }
        Ok(())
    }
}

/// The buffers of one HAL `AudioBufferList` for one IOProc call.
struct HalBuffers<'a> {
    buffers: &'a [AudioBuffer],
}

impl<'a> HalBuffers<'a> {
    /// # Safety
    /// `list` must point to a valid `AudioBufferList` with `mNumberBuffers` buffers whose data
    /// stays valid (and, for output, writable and not otherwise accessed) for `'a`.
    unsafe fn new(list: NonNull<AudioBufferList>) -> Self {
        let list = list.as_ptr().cast_const();
        // SAFETY: the caller guarantees the list and its trailing buffers; the slice is made
        // from the list pointer, so it covers buffers past the declared one-element array.
        let buffers = unsafe {
            let count = (*list).mNumberBuffers as usize;
            let first = core::ptr::addr_of!((*list).mBuffers).cast::<AudioBuffer>();
            core::slice::from_raw_parts(first, count)
        };
        Self { buffers }
    }

    /// Frames in this cycle, from the first buffer that carries channels.
    fn frames(&self) -> Option<usize> {
        self.buffers
            .iter()
            .find(|b| b.mNumberChannels > 0)
            .map(|b| frames_in(b.mDataByteSize, b.mNumberChannels))
    }

    /// Data pointer and sample count of buffer `index`, `None` for a disabled stream.
    fn samples(&self, index: usize) -> Option<(*mut f32, usize)> {
        let buffer = self.buffers.get(index)?;
        let data = buffer.mData.cast::<f32>();
        if data.is_null() || !data.is_aligned() {
            return None;
        }
        Some((data, buffer.mDataByteSize as usize / size_of::<f32>()))
    }
}

impl DeviceInput for HalBuffers<'_> {
    fn buffer(&self, index: usize) -> Option<&[f32]> {
        let (data, len) = self.samples(index)?;
        // SAFETY: the HAL's buffer holds `len` initialised samples for the duration of the call
        // (`HalBuffers::new`), and the input data is never written.
        Some(unsafe { core::slice::from_raw_parts(data, len) })
    }
}

impl DeviceOutput for HalBuffers<'_> {
    fn count(&self) -> usize {
        self.buffers.len()
    }

    fn buffer_mut(&mut self, index: usize) -> Option<&mut [f32]> {
        let (data, len) = self.samples(index)?;
        // SAFETY: the HAL's output buffer is writable for `len` samples during the call; the
        // `&mut self` borrow makes this slice the only one handed out at a time.
        Some(unsafe { core::slice::from_raw_parts_mut(data, len) })
    }
}

/// The cycle timing in a HAL time stamp.
fn cycle_time(stamp: &AudioTimeStamp) -> CycleTime {
    let host_ns = if stamp.mFlags.contains(AudioTimeStampFlags::HostTimeValid) {
        HostTime::from_native_ticks(stamp.mHostTime).as_nanos()
    } else {
        HostTime::now().as_nanos()
    };
    CycleTime {
        host_ns,
        sample_time: stamp
            .mFlags
            .contains(AudioTimeStampFlags::SampleTimeValid)
            .then_some(stamp.mSampleTime),
    }
}

/// The IOProc. Runs on the device's IO thread: no allocation, no lock, no unwinding out.
unsafe extern "C-unwind" fn io_proc(
    _device: AudioObjectID,
    _now: NonNull<AudioTimeStamp>,
    input_data: NonNull<AudioBufferList>,
    input_time: NonNull<AudioTimeStamp>,
    output_data: NonNull<AudioBufferList>,
    output_time: NonNull<AudioTimeStamp>,
    client: *mut c_void,
) -> i32 {
    // SAFETY: `client` is the `ProcContext` the IOProc id was created with; its `DeviceProc`
    // keeps it alive until after `AudioDeviceDestroyIOProcID`.
    let context = unsafe { &*client.cast_const().cast::<ProcContext>() };
    let Some(pass) = context.gate.enter() else {
        // Stopping: the HAL zeroed the output buffers already.
        return 0;
    };
    // Once per IO thread; afterwards a thread-local read.
    hyperion_rt::thread::run_start_hook();
    let _denormals = DenormalGuard::new();
    // SAFETY: the HAL passes buffer lists and time stamps valid for this call; the output data is
    // ours to write until we return.
    let (input, mut output, stamp) = unsafe {
        let stamp = if context.output_side {
            output_time
        } else {
            input_time
        };
        (
            HalBuffers::new(input_data),
            HalBuffers::new(output_data),
            cycle_time(stamp.as_ref()),
        )
    };
    let frames = if context.output_side {
        output.frames().or_else(|| input.frames())
    } else {
        input.frames().or_else(|| output.frames())
    }
    .unwrap_or(0);
    let fresh = pass.take_fresh();
    // SAFETY: only this function touches the cell, the HAL does not call one IOProc id
    // concurrently, and the gate pass keeps `stop` and `drop` waiting until we return.
    let cycle = unsafe { &mut *context.cycle.get() };
    let result = catch_unwind(AssertUnwindSafe(|| {
        cycle.run(frames, stamp, fresh, &input, &mut output);
    }));
    if result.is_err() {
        // A bug in the cycle itself (the callback's panics are caught inside): keep the device
        // silent from now on.
        context.gate.close();
        context.shared.invalidated.store(true, Ordering::Release);
        context.shared.hub.rt_panicked();
    }
    drop(pass);
    0
}

/// Device listener: runs on a HAL notification thread, never the IO thread.
unsafe extern "C-unwind" fn device_listener(
    device: AudioObjectID,
    count: u32,
    addresses: NonNull<AudioObjectPropertyAddress>,
    client: *mut c_void,
) -> i32 {
    let Some(context) = DEVICE_WATCHES.get(client.addr()) else {
        // The stream is gone: a late call.
        return 0;
    };
    // SAFETY: the HAL passes `count` addresses.
    let addresses =
        unsafe { core::slice::from_raw_parts(addresses.as_ptr().cast_const(), count as usize) };
    let _ = catch_unwind(AssertUnwindSafe(|| {
        for changed in addresses {
            context.changed(device, changed.mSelector);
        }
    }));
    0
}
