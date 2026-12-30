//! The [`AuUnit`] of an installed Audio Unit (macOS, `AudioToolbox` version 2 API). The
//! instance is made from its registered component; the stream format is 32-bit float,
//! non-interleaved, one buffer per channel; the unit pulls its input through a render callback
//! that hands it the processor's input buffers; state is the class info written as a binary
//! property list.
//!
//! Compile-checked from Windows (`aarch64-apple-darwin`) only; the tests at the end run on a Mac
//! against Apple's own units (`AUDelay`, `DLSMusicDevice`), which every macOS has.

use core::cell::UnsafeCell;
use core::ffi::{c_char, c_void};

use super::instance::{AuParameter, AuPreset, AuSetup, AuStatus, AuUnit, MAX_CHANNELS};
use super::pull::{Pulled, pull};
use super::{AuComponent, sys};
use crate::PluginError;

type AudioUnit = *mut c_void;
type CfRef = *const c_void;

const NO_ERR: AuStatus = 0;
const SCOPE_GLOBAL: u32 = 0;
const SCOPE_INPUT: u32 = 1;
const SCOPE_OUTPUT: u32 = 2;

const PROPERTY_CLASS_INFO: u32 = 0;
const PROPERTY_SAMPLE_RATE: u32 = 2;
const PROPERTY_PARAMETER_LIST: u32 = 3;
const PROPERTY_PARAMETER_INFO: u32 = 4;
const PROPERTY_STREAM_FORMAT: u32 = 8;
const PROPERTY_LATENCY: u32 = 12;
const PROPERTY_MAXIMUM_FRAMES: u32 = 14;
const PROPERTY_TAIL_TIME: u32 = 20;
const PROPERTY_BYPASS_EFFECT: u32 = 21;
const PROPERTY_SET_RENDER_CALLBACK: u32 = 23;
const PROPERTY_FACTORY_PRESETS: u32 = 24;
const PROPERTY_PRESENT_PRESET: u32 = 36;

/// `kAudioFormatLinearPCM`.
const FORMAT_LINEAR_PCM: u32 = super::four_cc(b"lpcm");
/// Float, packed, non-interleaved.
const FORMAT_FLAGS: u32 = 0x1 | 0x8 | 0x20;
/// `kAudioTimeStampSampleTimeValid`.
const TIME_SAMPLE_VALID: u32 = 1;

const PARAMETER_UNIT_INDEXED: u32 = 1;
const PARAMETER_UNIT_BOOLEAN: u32 = 2;
const PARAMETER_UNIT_CUSTOM: u32 = 26;
/// The host owns the name string it is handed (else the unit keeps it).
const PARAMETER_FLAG_NAME_RELEASE: u32 = 1 << 4;
const PARAMETER_FLAG_HAS_NAME: u32 = 1 << 27;
const PARAMETER_FLAG_WRITABLE: u32 = 1 << 31;

/// `kCFPropertyListBinaryFormat_v1_0`.
const PLIST_BINARY: isize = 200;
const UTF8: u32 = 0x0800_0100;
/// `kAUParameterListener_AnyParameter`.
const ANY_PARAMETER: u32 = u32::MAX;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct StreamFormat {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct SmpteTime {
    subframes: i16,
    subframe_divisor: i16,
    counter: u32,
    kind: u32,
    flags: u32,
    hours: i16,
    minutes: i16,
    seconds: i16,
    frames: i16,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct TimeStamp {
    sample_time: f64,
    host_time: u64,
    rate_scalar: f64,
    word_clock_time: u64,
    smpte: SmpteTime,
    flags: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Buffer {
    channels: u32,
    byte_size: u32,
    data: *mut c_void,
}

/// `AudioBufferList` with room for [`MAX_CHANNELS`] buffers.
#[repr(C)]
struct BufferList {
    count: u32,
    buffers: [Buffer; MAX_CHANNELS],
}

type RenderProc = unsafe extern "C" fn(
    ref_con: *mut c_void,
    flags: *mut u32,
    time: *const TimeStamp,
    bus: u32,
    frames: u32,
    data: *mut BufferList,
) -> AuStatus;

#[repr(C)]
struct RenderCallback {
    proc_: RenderProc,
    ref_con: *mut c_void,
}

#[repr(C)]
struct ParameterInfo {
    name: [c_char; 52],
    unit_name: CfRef,
    clump_id: u32,
    cf_name: CfRef,
    unit: u32,
    min: f32,
    max: f32,
    default: f32,
    flags: u32,
}

/// `AUPreset`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Preset {
    number: i32,
    name: CfRef,
}

/// `AudioUnitParameter`.
#[repr(C)]
struct ParameterAddress {
    unit: AudioUnit,
    id: u32,
    scope: u32,
    element: u32,
}

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AUParameterListenerNotify(
        listener: *mut c_void,
        object: *mut c_void,
        parameter: *const ParameterAddress,
    ) -> AuStatus;
    fn AudioComponentInstanceNew(component: *mut c_void, out: *mut AudioUnit) -> AuStatus;
    fn AudioComponentInstanceDispose(unit: AudioUnit) -> AuStatus;
    fn AudioUnitInitialize(unit: AudioUnit) -> AuStatus;
    fn AudioUnitUninitialize(unit: AudioUnit) -> AuStatus;
    fn AudioUnitReset(unit: AudioUnit, scope: u32, element: u32) -> AuStatus;
    fn AudioUnitSetProperty(
        unit: AudioUnit,
        id: u32,
        scope: u32,
        element: u32,
        data: *const c_void,
        size: u32,
    ) -> AuStatus;
    fn AudioUnitGetProperty(
        unit: AudioUnit,
        id: u32,
        scope: u32,
        element: u32,
        data: *mut c_void,
        size: *mut u32,
    ) -> AuStatus;
    fn AudioUnitGetPropertyInfo(
        unit: AudioUnit,
        id: u32,
        scope: u32,
        element: u32,
        size: *mut u32,
        writable: *mut u8,
    ) -> AuStatus;
    fn AudioUnitGetParameter(
        unit: AudioUnit,
        id: u32,
        scope: u32,
        element: u32,
        value: *mut f32,
    ) -> AuStatus;
    fn AudioUnitSetParameter(
        unit: AudioUnit,
        id: u32,
        scope: u32,
        element: u32,
        value: f32,
        offset: u32,
    ) -> AuStatus;
    fn AudioUnitRender(
        unit: AudioUnit,
        flags: *mut u32,
        time: *const TimeStamp,
        bus: u32,
        frames: u32,
        data: *mut BufferList,
    ) -> AuStatus;
    fn MusicDeviceMIDIEvent(
        unit: AudioUnit,
        status: u32,
        data1: u32,
        data2: u32,
        offset: u32,
    ) -> AuStatus;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFPropertyListCreateData(
        allocator: CfRef,
        list: CfRef,
        format: isize,
        options: usize,
        error: *mut CfRef,
    ) -> CfRef;
    fn CFPropertyListCreateWithData(
        allocator: CfRef,
        data: CfRef,
        options: usize,
        format: *mut isize,
        error: *mut CfRef,
    ) -> CfRef;
    fn CFArrayGetCount(array: CfRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CfRef, index: isize) -> *const c_void;
    fn CFStringCreateWithBytes(
        allocator: CfRef,
        bytes: *const u8,
        length: isize,
        encoding: u32,
        external: u8,
    ) -> CfRef;
    fn CFDataCreate(allocator: CfRef, bytes: *const u8, length: isize) -> CfRef;
    fn CFDataGetLength(data: CfRef) -> isize;
    fn CFDataGetBytePtr(data: CfRef) -> *const u8;
    fn CFStringGetLength(string: CfRef) -> isize;
    fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
    fn CFStringGetCString(string: CfRef, buffer: *mut c_char, size: isize, encoding: u32) -> u8;
    fn CFRelease(object: CfRef);
}

/// The input the unit pulls during one render.
struct RenderInput {
    /// The block's input channels (`count` of them, each `frames` long).
    channels: [*const f32; MAX_CHANNELS],
    count: usize,
    /// Frames of this render: the most a pull may hand out.
    frames: usize,
    /// Zeros, the largest block long (allocated by `initialize`): lent for a channel the
    /// processor has no input for.
    silence: Vec<f32>,
}

/// One instance of an installed Audio Unit.
pub(super) struct ToolboxUnit {
    unit: AudioUnit,
    /// The input callback's state. Boxed so its address, which is the callback's `ref_con`,
    /// never moves while the unit may call it, even if the `ToolboxUnit` itself moves. Written by
    /// `initialize` (silence) and `render` (the block's input) and read by the callback inside
    /// `render`; freed only after the unit is disposed (see `Drop`).
    input: Box<UnsafeCell<RenderInput>>,
    /// Whether the unit has a MIDI input (instruments and music effects).
    midi: bool,
}

// SAFETY: the `AudioUnit` is used from the control thread for set-up, parameters and state, and
// from one audio thread at a time for render, MIDI, parameter changes and reset: the threading
// the Audio Unit API allows. Moving the value to another thread moves only the handle and the box
// pointer; the callback state stays where the unit was told it is.
unsafe impl Send for ToolboxUnit {}
// SAFETY: shared references make the calls listed for `Send`. `input` is touched by exactly two
// methods: `initialize`, which runs on the control thread inside `Processor::prepare`, and
// `render` (with the callback the unit runs synchronously inside it, on the same thread), which
// runs inside `Processor::process`. The processor contract never runs `prepare` and `process` at
// the same time (prepare happens before processing starts or while it is stopped), and only the
// one processor calls `render`. The control-thread calls that may run while the audio thread
// renders (`reset` is audio-thread too; `parameters`, `parameter`, `set_parameter`, state,
// latency) never touch `input`.
unsafe impl Sync for ToolboxUnit {}

/// The text of a `CFString`; releases it when `owned`.
fn cf_text(string: CfRef, owned: bool) -> String {
    if string.is_null() {
        return String::new();
    }
    // SAFETY: `string` is a valid CFString (from the parameter info).
    let size = unsafe { CFStringGetMaximumSizeForEncoding(CFStringGetLength(string), UTF8) };
    let mut buffer = vec![0_u8; usize::try_from(size).unwrap_or(0) + 1];
    // SAFETY: `buffer` is writable for the size passed, which includes the terminator.
    let ok = unsafe {
        CFStringGetCString(
            string,
            buffer.as_mut_ptr().cast::<c_char>(),
            isize::try_from(buffer.len()).unwrap_or(isize::MAX),
            UTF8,
        )
    };
    if owned {
        // SAFETY: the caller handed over this reference; it is not used afterwards.
        unsafe { CFRelease(string) };
    }
    if ok == 0 {
        return String::new();
    }
    let end = buffer.iter().position(|&b| b == 0).unwrap_or(buffer.len());
    String::from_utf8_lossy(&buffer[..end]).into_owned()
}

/// Unit text for a parameter unit code (the common ones; others show none).
fn unit_text(code: u32) -> &'static str {
    match code {
        3 => "%",
        4 => "s",
        8 => "Hz",
        9 => "ct",
        10 => "st",
        13 => "dB",
        15 => "°",
        22 => "BPM",
        24 => "ms",
        _ => "",
    }
}

/// The input callback: copies the processor's input into the buffers the unit asks for.
unsafe extern "C" fn pull_input(
    ref_con: *mut c_void,
    _flags: *mut u32,
    _time: *const TimeStamp,
    _bus: u32,
    frames: u32,
    data: *mut BufferList,
) -> AuStatus {
    debug_assert!(!ref_con.is_null() && !data.is_null());
    if ref_con.is_null() || data.is_null() {
        return -50;
    }
    // SAFETY: `ref_con` is the boxed `RenderInput` of the `ToolboxUnit` that registered this
    // callback in `initialize`; the box never moves and is freed only after the unit is disposed
    // (`Drop`), so it is alive whenever the unit calls. The unit calls only inside
    // `AudioUnitRender`, from `render`, which filled the block's input first, on this thread.
    // `data` is the unit's buffer list for this pull.
    let (input, list) = unsafe {
        let cell = &*ref_con.cast_const().cast::<UnsafeCell<RenderInput>>();
        (&*cell.get(), &mut *data)
    };
    let count = usize::try_from(list.count).unwrap_or(0).min(MAX_CHANNELS);
    let asked = usize::try_from(frames).unwrap_or(0);
    for (index, buffer) in list.buffers.iter_mut().take(count).enumerate() {
        let source = (index < input.count).then(|| {
            // SAFETY: `render` stored `count` pointers to channels of `frames` frames each,
            // alive for this render.
            unsafe { core::slice::from_raw_parts(input.channels[index], input.frames) }
        });
        let capacity = usize::try_from(buffer.byte_size).unwrap_or(0) / core::mem::size_of::<f32>();
        let target = (!buffer.data.is_null()).then(|| {
            // SAFETY: the unit lends `byte_size` bytes at `data` for this pull.
            unsafe { core::slice::from_raw_parts_mut(buffer.data.cast::<f32>(), capacity) }
        });
        match pull(asked, input.frames, target, source, &input.silence) {
            Pulled::Copied(written) => {
                buffer.byte_size =
                    u32::try_from(written * core::mem::size_of::<f32>()).unwrap_or(0);
            }
            Pulled::Lend(lent) => {
                // The unit reads input buffers it is lent; it does not write them.
                buffer.data = lent.as_ptr().cast_mut().cast::<c_void>();
                buffer.byte_size = u32::try_from(core::mem::size_of_val(lent)).unwrap_or(0);
            }
        }
    }
    NO_ERR
}

impl ToolboxUnit {
    /// A new instance of the registered `component`.
    pub(super) fn open(component: AuComponent) -> Result<Self, PluginError> {
        let handle = sys::component(component)
            .ok_or_else(|| PluginError::NotFound(component.identifier()))?;
        let mut unit: AudioUnit = core::ptr::null_mut();
        // SAFETY: `handle` is a registered component; `unit` receives the new instance.
        let status = unsafe { AudioComponentInstanceNew(handle, &raw mut unit) };
        if status != NO_ERR || unit.is_null() {
            return Err(PluginError::LoadFailed(format!(
                "AudioComponentInstanceNew failed ({status})"
            )));
        }
        Ok(Self {
            unit,
            input: Box::new(UnsafeCell::new(RenderInput {
                channels: [core::ptr::null(); MAX_CHANNELS],
                count: 0,
                frames: 0,
                silence: Vec::new(),
            })),
            midi: matches!(
                component.kind,
                super::TYPE_MUSIC_DEVICE | super::TYPE_MUSIC_EFFECT | super::TYPE_MIDI_PROCESSOR
            ),
        })
    }

    fn set<T>(&self, id: u32, scope: u32, value: &T) -> Result<(), AuStatus> {
        let size = u32::try_from(core::mem::size_of::<T>()).unwrap_or(u32::MAX);
        // SAFETY: `value` is a live `T`, the property's type, of `size` bytes.
        let status = unsafe {
            AudioUnitSetProperty(
                self.unit,
                id,
                scope,
                0,
                core::ptr::from_ref(value).cast::<c_void>(),
                size,
            )
        };
        if status == NO_ERR {
            Ok(())
        } else {
            Err(status)
        }
    }

    /// Reads a global property of type `T` into `value`; `false` leaves it to be ignored.
    fn get<T: Copy>(&self, id: u32, value: &mut T) -> bool {
        let mut size = u32::try_from(core::mem::size_of::<T>()).unwrap_or(0);
        // SAFETY: `value` is writable for `size` bytes, the property's type (every caller's
        // `T` is the type Apple's header names for `id`).
        let status = unsafe {
            AudioUnitGetProperty(
                self.unit,
                id,
                SCOPE_GLOBAL,
                0,
                core::ptr::from_mut(value).cast::<c_void>(),
                &raw mut size,
            )
        };
        status == NO_ERR
    }

    fn get_f64(&self, id: u32) -> f64 {
        let mut value = 0.0_f64;
        if self.get(id, &mut value) { value } else { 0.0 }
    }

    fn format(sample_rate: f64, channels: u32) -> StreamFormat {
        StreamFormat {
            sample_rate,
            format_id: FORMAT_LINEAR_PCM,
            format_flags: FORMAT_FLAGS,
            bytes_per_packet: 4,
            frames_per_packet: 1,
            bytes_per_frame: 4,
            channels_per_frame: channels,
            bits_per_channel: 32,
            reserved: 0,
        }
    }
}

impl Drop for ToolboxUnit {
    fn drop(&mut self) {
        // The unit goes first: once disposed it can no longer call `pull_input`, so the boxed
        // callback state (dropped after this body, with the fields) is never reached freed.
        // SAFETY: the instance is ours and is not used after this.
        unsafe {
            AudioUnitUninitialize(self.unit);
            AudioComponentInstanceDispose(self.unit);
        }
    }
}

impl AuUnit for ToolboxUnit {
    fn native_handle(&self) -> *mut c_void {
        self.unit
    }

    fn initialize(&self, setup: &AuSetup) -> Result<(), AuStatus> {
        self.set(PROPERTY_SAMPLE_RATE, SCOPE_OUTPUT, &setup.sample_rate)?;
        self.set(PROPERTY_MAXIMUM_FRAMES, SCOPE_GLOBAL, &setup.max_frames)?;
        self.set(
            PROPERTY_STREAM_FORMAT,
            SCOPE_OUTPUT,
            &Self::format(setup.sample_rate, setup.outputs),
        )?;
        // SAFETY: control thread inside `Processor::prepare`, never while `render` runs (see the
        // `Sync` note); the silence buffer is sized before the unit can pull.
        unsafe {
            let input = &mut *self.input.get();
            input.silence.clear();
            input
                .silence
                .resize(usize::try_from(setup.max_frames).unwrap_or(0), 0.0);
        }
        if setup.inputs > 0 {
            self.set(
                PROPERTY_STREAM_FORMAT,
                SCOPE_INPUT,
                &Self::format(setup.sample_rate, setup.inputs),
            )?;
            // The box's address: stable for the unit's life (see `input`).
            let ref_con = core::ptr::from_ref::<UnsafeCell<RenderInput>>(&self.input)
                .cast_mut()
                .cast::<c_void>();
            debug_assert_eq!(
                ref_con.cast_const(),
                self.input.get().cast_const().cast::<c_void>()
            );
            let callback = RenderCallback {
                proc_: pull_input,
                ref_con,
            };
            self.set(PROPERTY_SET_RENDER_CALLBACK, SCOPE_INPUT, &callback)?;
        }
        // SAFETY: a live, configured instance.
        let status = unsafe { AudioUnitInitialize(self.unit) };
        if status == NO_ERR {
            Ok(())
        } else {
            Err(status)
        }
    }

    fn uninitialize(&self) {
        // SAFETY: a live instance; uninitialising an uninitialised unit is allowed.
        unsafe { AudioUnitUninitialize(self.unit) };
    }

    fn reset(&self) {
        // SAFETY: a live instance.
        unsafe { AudioUnitReset(self.unit, SCOPE_GLOBAL, 0) };
    }

    fn render(
        &self,
        inputs: &[&[f32]],
        outputs: &mut [&mut [f32]],
        frames: u32,
        sample_time: f64,
    ) -> Result<(), AuStatus> {
        // SAFETY: only this call and the callback inside it touch `input` now (see `Sync`).
        unsafe {
            let input = &mut *self.input.get();
            input.count = inputs.len().min(MAX_CHANNELS);
            input.frames = usize::try_from(frames)
                .unwrap_or(0)
                .min(inputs.iter().map(|c| c.len()).min().unwrap_or(usize::MAX));
            for (slot, channel) in input.channels.iter_mut().zip(inputs) {
                *slot = channel.as_ptr();
            }
        }
        let byte_size = frames.saturating_mul(4);
        let mut list = BufferList {
            count: u32::try_from(outputs.len().min(MAX_CHANNELS)).unwrap_or(0),
            buffers: [Buffer {
                channels: 1,
                byte_size,
                data: core::ptr::null_mut(),
            }; MAX_CHANNELS],
        };
        for (buffer, channel) in list.buffers.iter_mut().zip(outputs.iter_mut()) {
            buffer.data = channel.as_mut_ptr().cast::<c_void>();
        }
        let time = TimeStamp {
            sample_time,
            flags: TIME_SAMPLE_VALID,
            ..TimeStamp::default()
        };
        let mut flags = 0_u32;
        // SAFETY: `list` names `frames` writable frames per output channel and `time` is
        // valid for the call; the input callback reads `input`, set above.
        let status = unsafe {
            AudioUnitRender(
                self.unit,
                &raw mut flags,
                &raw const time,
                0,
                frames,
                &raw mut list,
            )
        };
        if status != NO_ERR {
            return Err(status);
        }
        // A unit may answer with its own buffers instead of ours: copy them over.
        let frames = usize::try_from(frames).unwrap_or(0);
        for (buffer, channel) in list.buffers.iter().zip(outputs.iter_mut()) {
            let data = buffer.data.cast::<f32>();
            if !data.is_null() && data != channel.as_mut_ptr() {
                // SAFETY: the unit's buffer holds `frames` rendered frames for this call.
                let rendered = unsafe { core::slice::from_raw_parts(data, frames) };
                channel[..frames].copy_from_slice(rendered);
            }
        }
        Ok(())
    }

    fn midi(&self, message: &[u8], offset: u32) {
        if !self.midi || message.is_empty() {
            return;
        }
        let byte = |i: usize| u32::from(message.get(i).copied().unwrap_or(0));
        // SAFETY: a live instance of a unit that takes MIDI.
        unsafe { MusicDeviceMIDIEvent(self.unit, byte(0), byte(1), byte(2), offset) };
    }

    fn parameters(&self) -> Vec<AuParameter> {
        let mut size = 0_u32;
        let mut writable = 0_u8;
        // SAFETY: a live instance; `size` and `writable` receive the answer.
        let status = unsafe {
            AudioUnitGetPropertyInfo(
                self.unit,
                PROPERTY_PARAMETER_LIST,
                SCOPE_GLOBAL,
                0,
                &raw mut size,
                &raw mut writable,
            )
        };
        if status != NO_ERR || size == 0 {
            return Vec::new();
        }
        let mut ids = vec![0_u32; usize::try_from(size).unwrap_or(0) / 4];
        // SAFETY: `ids` is writable for `size` bytes.
        let status = unsafe {
            AudioUnitGetProperty(
                self.unit,
                PROPERTY_PARAMETER_LIST,
                SCOPE_GLOBAL,
                0,
                ids.as_mut_ptr().cast::<c_void>(),
                &raw mut size,
            )
        };
        if status != NO_ERR {
            return Vec::new();
        }
        ids.truncate(usize::try_from(size).unwrap_or(0) / 4);
        ids.into_iter()
            .filter_map(|id| {
                // SAFETY: an all-zero `ParameterInfo` is valid (null strings, zero numbers).
                let mut info: ParameterInfo = unsafe { core::mem::zeroed() };
                let mut size = u32::try_from(core::mem::size_of::<ParameterInfo>()).ok()?;
                // SAFETY: `info` is writable for `size` bytes; the element is the id.
                let status = unsafe {
                    AudioUnitGetProperty(
                        self.unit,
                        PROPERTY_PARAMETER_INFO,
                        SCOPE_GLOBAL,
                        id,
                        (&raw mut info).cast::<c_void>(),
                        &raw mut size,
                    )
                };
                if status != NO_ERR {
                    return None;
                }
                let name = if info.flags & PARAMETER_FLAG_HAS_NAME != 0 {
                    // Ours to release only when the unit says so: a unit that keeps its
                    // name string would crash on the next read otherwise.
                    cf_text(info.cf_name, info.flags & PARAMETER_FLAG_NAME_RELEASE != 0)
                } else {
                    let end = info.name.iter().position(|&c| c == 0).unwrap_or(52);
                    let bytes: Vec<u8> = info.name[..end]
                        .iter()
                        .map(|&c| c.cast_unsigned())
                        .collect();
                    String::from_utf8_lossy(&bytes).into_owned()
                };
                let unit = if info.unit == PARAMETER_UNIT_CUSTOM {
                    cf_text(info.unit_name, false)
                } else {
                    unit_text(info.unit).to_owned()
                };
                Some(AuParameter {
                    id,
                    name,
                    unit,
                    min: info.min,
                    max: info.max,
                    default: info.default,
                    writable: info.flags & PARAMETER_FLAG_WRITABLE != 0,
                    stepped: matches!(info.unit, PARAMETER_UNIT_INDEXED | PARAMETER_UNIT_BOOLEAN),
                })
            })
            .collect()
    }

    fn parameter(&self, id: u32) -> f32 {
        let mut value = 0.0_f32;
        // SAFETY: a live instance; `value` receives the answer.
        let status =
            unsafe { AudioUnitGetParameter(self.unit, id, SCOPE_GLOBAL, 0, &raw mut value) };
        if status == NO_ERR { value } else { 0.0 }
    }

    fn set_parameter(&self, id: u32, value: f32, offset: u32) {
        // SAFETY: a live instance.
        unsafe { AudioUnitSetParameter(self.unit, id, SCOPE_GLOBAL, 0, value, offset) };
    }

    fn announce(&self, id: Option<u32>) {
        let address = ParameterAddress {
            unit: self.unit,
            id: id.unwrap_or(ANY_PARAMETER),
            scope: SCOPE_GLOBAL,
            element: 0,
        };
        // SAFETY: `address` names a parameter of a live instance and outlives the call; no
        // listener or object of ours is the sender.
        unsafe {
            AUParameterListenerNotify(
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                &raw const address,
            )
        };
    }

    fn presets(&self) -> Vec<AuPreset> {
        let mut list: CfRef = core::ptr::null();
        if !self.get(PROPERTY_FACTORY_PRESETS, &mut list) || list.is_null() {
            return Vec::new();
        }
        // SAFETY: `list` is the CFArray of presets the unit handed us.
        let count = unsafe { CFArrayGetCount(list) };
        let presets = (0..count)
            .filter_map(|index| {
                // SAFETY: `index` is inside the array; its entries are `AUPreset` pointers that
                // stay valid while we hold the array.
                let preset = unsafe {
                    CFArrayGetValueAtIndex(list, index)
                        .cast::<Preset>()
                        .as_ref()
                }?;
                Some(AuPreset {
                    number: preset.number,
                    // The name belongs to the unit.
                    name: cf_text(preset.name, false),
                })
            })
            .collect();
        // SAFETY: our reference to the array, not used afterwards.
        unsafe { CFRelease(list) };
        presets
    }

    fn current_preset(&self) -> Option<i32> {
        let mut preset = Preset {
            number: -1,
            name: core::ptr::null(),
        };
        if !self.get(PROPERTY_PRESENT_PRESET, &mut preset) {
            return None;
        }
        if !preset.name.is_null() {
            // SAFETY: the property hands over a reference to the name.
            unsafe { CFRelease(preset.name) };
        }
        Some(preset.number)
    }

    fn set_preset(&self, preset: &AuPreset) -> Result<(), AuStatus> {
        let length = isize::try_from(preset.name.len()).map_err(|_| -50)?;
        // SAFETY: the name is readable for `length` bytes of UTF-8; the string is ours.
        let name = unsafe {
            CFStringCreateWithBytes(core::ptr::null(), preset.name.as_ptr(), length, UTF8, 0)
        };
        if name.is_null() {
            return Err(-50);
        }
        let result = self.set(
            PROPERTY_PRESENT_PRESET,
            SCOPE_GLOBAL,
            &Preset {
                number: preset.number,
                name,
            },
        );
        // SAFETY: our reference; the unit keeps what it needs.
        unsafe { CFRelease(name) };
        result
    }

    fn set_bypassed(&self, bypassed: bool) -> Result<(), AuStatus> {
        self.set(PROPERTY_BYPASS_EFFECT, SCOPE_GLOBAL, &u32::from(bypassed))
    }

    fn latency_seconds(&self) -> f64 {
        self.get_f64(PROPERTY_LATENCY)
    }

    fn tail_seconds(&self) -> f64 {
        self.get_f64(PROPERTY_TAIL_TIME)
    }

    fn save_state(&self) -> Result<Vec<u8>, AuStatus> {
        let mut list: CfRef = core::ptr::null();
        let mut size = u32::try_from(core::mem::size_of::<CfRef>()).unwrap_or(8);
        // SAFETY: `list` receives a property list we own.
        let status = unsafe {
            AudioUnitGetProperty(
                self.unit,
                PROPERTY_CLASS_INFO,
                SCOPE_GLOBAL,
                0,
                (&raw mut list).cast::<c_void>(),
                &raw mut size,
            )
        };
        if status != NO_ERR || list.is_null() {
            return Err(if status == NO_ERR { -1 } else { status });
        }
        // SAFETY: `list` is a valid property list; the data we get is ours to release.
        let data = unsafe {
            CFPropertyListCreateData(
                core::ptr::null(),
                list,
                PLIST_BINARY,
                0,
                core::ptr::null_mut(),
            )
        };
        // SAFETY: releases the class info reference handed to us above.
        unsafe { CFRelease(list) };
        if data.is_null() {
            return Err(-1);
        }
        // SAFETY: `data` is a valid CFData of that length.
        let bytes = unsafe {
            let length = usize::try_from(CFDataGetLength(data)).unwrap_or(0);
            core::slice::from_raw_parts(CFDataGetBytePtr(data), length).to_vec()
        };
        // SAFETY: our reference, not used afterwards.
        unsafe { CFRelease(data) };
        Ok(bytes)
    }

    fn load_state(&self, bytes: &[u8]) -> Result<(), AuStatus> {
        let length = isize::try_from(bytes.len()).map_err(|_| -50)?;
        // SAFETY: `bytes` is readable for `length` bytes; the copy is ours to release.
        let data = unsafe { CFDataCreate(core::ptr::null(), bytes.as_ptr(), length) };
        if data.is_null() {
            return Err(-50);
        }
        // SAFETY: `data` is a valid CFData; the list we get is ours to release.
        let list = unsafe {
            CFPropertyListCreateWithData(
                core::ptr::null(),
                data,
                0,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
            )
        };
        // SAFETY: our reference, not used afterwards.
        unsafe { CFRelease(data) };
        if list.is_null() {
            return Err(-50);
        }
        let result = self.set(PROPERTY_CLASS_INFO, SCOPE_GLOBAL, &list);
        // SAFETY: our reference; the unit keeps what it needs.
        unsafe { CFRelease(list) };
        result
    }
}

#[cfg(test)]
mod tests {
    use hyperion_core::buffer::AudioBuffer;
    use hyperion_core::event::EventBuffer;
    use hyperion_core::transport::TransportInfo;
    use hyperion_core::{BusLayout, PrepareInfo, ProcessContext, ProcessMode, ProcessStatus};

    use super::super::{AuFormat, four_cc};
    use crate::{InstantiateConfig, PluginFormat, PluginFormatKind};

    /// Apple's delay effect and General MIDI synth, present on every macOS.
    const DELAY: &str = "au:aufx.dely.appl";
    const SYNTH: &str = "au:aumu.dls%20.appl";

    fn instance(identifier: &str) -> crate::PluginInstance {
        let format = AuFormat::new();
        let found = format
            .scan(std::path::Path::new(identifier))
            .expect("Apple's unit is installed");
        format
            .instantiate(&found[0], &InstantiateConfig::new(48_000.0, 256))
            .expect("the unit opens")
    }

    #[test]
    fn apples_delay_renders_keeps_its_parameters_and_state() {
        let mut instance = instance(DELAY);
        assert!(!instance.controller.params().is_empty());
        let state = instance.controller.save_state().unwrap();
        assert_eq!(state.format, PluginFormatKind::Au);
        instance.controller.load_state(&state).unwrap();
        instance
            .processor
            .prepare(&PrepareInfo {
                sample_rate: 48_000.0,
                max_block_frames: 256,
                mode: ProcessMode::Offline,
                layout: BusLayout::stereo_effect(),
            })
            .unwrap();
        let mut buffer = AudioBuffer::new(2, 256);
        buffer.channel_mut(0)[0] = 1.0;
        let transport = TransportInfo::default();
        let mut out = EventBuffer::with_capacity(1);
        let mut ctx = ProcessContext {
            frames: 256,
            main: buffer.view_mut(),
            aux_inputs: &[],
            aux_outputs: &mut [],
            events_in: &[],
            events_out: &mut out,
            sysex_in: &[],
            transport: &transport,
        };
        assert_eq!(
            instance.processor.process(&mut ctx),
            ProcessStatus::Continue
        );
        instance.processor.release();
        let _ = four_cc(b"dely");
    }

    /// One block of 256 frames through a prepared instance; the left channel.
    fn block(
        instance: &mut crate::PluginInstance,
        input: f32,
        events: &[hyperion_core::event::Event],
    ) -> Vec<f32> {
        let mut buffer = AudioBuffer::new(2, 256);
        for channel in 0..2 {
            buffer.channel_mut(channel).fill(input);
        }
        let transport = TransportInfo::default();
        let mut out = EventBuffer::with_capacity(1);
        let mut ctx = ProcessContext {
            frames: 256,
            main: buffer.view_mut(),
            aux_inputs: &[],
            aux_outputs: &mut [],
            events_in: events,
            events_out: &mut out,
            sysex_in: &[],
            transport: &transport,
        };
        assert_eq!(
            instance.processor.process(&mut ctx),
            ProcessStatus::Continue
        );
        buffer.channel(0).to_vec()
    }

    fn prepare(instance: &mut crate::PluginInstance, layout: BusLayout) {
        instance
            .processor
            .prepare(&PrepareInfo {
                sample_rate: 48_000.0,
                max_block_frames: 256,
                mode: ProcessMode::Offline,
                layout,
            })
            .unwrap();
    }

    fn peak(samples: &[f32]) -> f32 {
        samples.iter().fold(0.0, |most, s| most.max(s.abs()))
    }

    #[test]
    fn apples_synth_takes_midi() {
        use hyperion_core::event::{Event, EventBody, NoteId};
        let mut instance = instance(SYNTH);
        assert!(instance.controller.accepts_midi());
        prepare(&mut instance, BusLayout::stereo_instrument());
        assert!(peak(&block(&mut instance, 0.0, &[])) < 1e-4, "no note yet");
        let note = Event::new(
            0,
            EventBody::NoteOn {
                channel: 0,
                key: 60,
                velocity: 1.0,
                note_id: NoteId::default(),
                tuning: 0.0,
            },
        );
        let mut loudest = peak(&block(&mut instance, 0.0, &[note]));
        for _ in 0..40 {
            loudest = loudest.max(peak(&block(&mut instance, 0.0, &[])));
        }
        assert!(loudest > 0.001, "the note sounds: {loudest}");
    }

    /// An automation event moves the unit's parameter and what is heard: Apple's delay at
    /// 0 % wet passes the input, at 100 % the delay line is still silent.
    #[test]
    fn automation_moves_apples_delay() {
        use hyperion_core::event::{Event, EventBody};
        let mut instance = instance(DELAY);
        prepare(&mut instance, BusLayout::stereo_effect());
        let mix = instance
            .controller
            .params()
            .iter()
            .find(|p| p.name.to_lowercase().contains("mix"))
            .expect("the wet/dry mix")
            .id;
        let to = |value: f64| [Event::new(0, EventBody::Param { id: mix, value })];
        let last = |samples: Vec<f32>| samples[255];
        block(&mut instance, 0.5, &to(0.0));
        let dry = last(block(&mut instance, 0.5, &[]));
        block(&mut instance, 0.5, &to(1.0));
        let wet = last(block(&mut instance, 0.5, &[]));
        assert!((dry - 0.5).abs() < 0.01, "{dry}");
        assert!(wet.abs() < 0.05, "{wet}");
        assert!((instance.controller.param_value(mix) - 1.0).abs() < 1e-3);
    }

    /// Apple ships effects with factory presets: they are listed as programs and chosen.
    #[test]
    fn apples_factory_presets_are_programs() {
        let mut found = 0;
        for id in [
            "au:aufx.dist.appl",
            "au:aufx.mrev.appl",
            "au:aufx.rvb2.appl",
        ] {
            let format = AuFormat::new();
            let Ok(unit) = format.scan(std::path::Path::new(id)) else {
                continue;
            };
            let mut instance = format
                .instantiate(&unit[0], &InstantiateConfig::new(48_000.0, 256))
                .expect("the unit opens");
            let programs = instance.controller.programs();
            if programs.len() < 2 {
                continue;
            }
            found += 1;
            assert!(programs.iter().all(|name| !name.is_empty()), "{programs:?}");
            for index in [1, 0] {
                let state = instance.controller.set_program(index).unwrap();
                assert!(!state.data.is_empty());
                assert_eq!(instance.controller.current_program(), Some(index), "{id}");
            }
        }
        assert!(found > 0, "no Apple effect with factory presets");
    }

    #[test]
    fn a_unit_that_is_not_installed_is_not_found() {
        let format = AuFormat::new();
        let error = format
            .scan(std::path::Path::new("au:aufx.none.none"))
            .unwrap_err();
        assert!(matches!(error, crate::PluginError::NotFound(_)), "{error}");
    }
}
