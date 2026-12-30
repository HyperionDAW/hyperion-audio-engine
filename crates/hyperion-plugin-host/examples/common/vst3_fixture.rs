//! Shared code of the VST3 test plugins (fixtures). Each plugin kind exercises one area of the
//! host; the integration tests in `tests/vst3_host.rs` describe the expected behaviour.
//!
//! | Class | Layout | What it checks |
//! | --- | --- | --- |
//! | Gain | single object, stereo effect | sample-accurate automation, bypass parameter, state |
//! | Latency | separate component/controller | connection points, messages, latency changes |
//! | Inspector | single object, instrument, event buses | events, MIDI mapping, tuning note expression, process context, programs |
//! | Sidechain | no controller, aux input | bus negotiation, aux routing, tail |
//! | Crash | effect | crash containment (raises an access violation in `process`) |
//! | Multi Out | no controller, instrument: stereo main, stereo `Aux 1`, mono `Aux 2` | multi-output routing |
//!
//! The gain fixture also has an editor view ([`TestView`]): logical size 400 x 300, resizable
//! down to 200 x 150, content-scale aware (it asks the host frame to resize when the scale
//! changes).

use std::ffi::{CStr, c_char, c_void};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use vst3::Steinberg::Vst::{
    AudioBusBuffers, BusDirections_, BusInfo, BusInfo_::BusFlags_, BusTypes_, IAttributeListTrait,
    IComponentHandler, IComponentHandlerTrait, IConnectionPoint, IConnectionPointTrait, IEventList,
    IEventListTrait, IHostApplication, IHostApplicationTrait, IMessage, IMessageTrait,
    IParamValueQueue, IParamValueQueueTrait, IParameterChanges, IParameterChangesTrait,
    MediaTypes_, ParamID, ParamValue, ParameterInfo, ParameterInfo_::ParameterFlags_, ProcessData,
    ProcessSetup, ProgramListID, ProgramListInfo, RestartFlags_, SpeakerArr, SpeakerArrangement,
    String128, TChar, UnitID, UnitInfo, kInfiniteTail, kNoProgramListId, kRootUnitId,
};
use vst3::Steinberg::{
    FIDString, FUnknown, IBStream, IBStreamTrait, IPlugFrame, IPlugFrameTrait, IPlugView,
    IPlugViewContentScaleSupport, IPlugViewContentScaleSupportTrait, IPlugViewTrait, TBool, TUID,
    ViewRect, char16, int16, int32, kInvalidArgument, kResultFalse, kResultOk, kResultTrue,
    tresult,
};
use vst3::{ComPtr, ComRef, Interface, uid};

// ---------------------------------------------------------------------------------------------
// Class ids and names
// ---------------------------------------------------------------------------------------------

/// Gain effect (single component + controller object).
pub const GAIN_CID: TUID = uid(0x4859_5045, 0x5249_4F4E, 0x0000_0001, 0x0000_0001);
/// Gain effect whose component keeps its own values ([`Core::with_split_state`]); exported by
/// the `hyperion_test_vst3_split` module only.
pub const SPLIT_GAIN_CID: TUID = uid(0x4859_5045, 0x5249_4F4E, 0x0000_0001, 0x0000_0002);
/// Latency effect, component half.
pub const LATENCY_CID: TUID = uid(0x4859_5045, 0x5249_4F4E, 0x0000_0002, 0x0000_0001);
/// Latency effect, controller half.
pub const LATENCY_CONTROLLER_CID: TUID = uid(0x4859_5045, 0x5249_4F4E, 0x0000_0002, 0x0000_0002);
/// Event/context inspector instrument.
pub const INSPECTOR_CID: TUID = uid(0x4859_5045, 0x5249_4F4E, 0x0000_0003, 0x0000_0001);
/// Sidechain mixer without controller.
pub const SIDECHAIN_CID: TUID = uid(0x4859_5045, 0x5249_4F4E, 0x0000_0004, 0x0000_0001);
/// Deliberately crashing effect.
pub const CRASH_CID: TUID = uid(0x4859_5045, 0x5249_4F4E, 0x0000_0005, 0x0000_0001);
/// Multi-output instrument without controller.
pub const MULTI_OUT_CID: TUID = uid(0x4859_5045, 0x5249_4F4E, 0x0000_0006, 0x0000_0001);

/// Factory vendor.
pub const VENDOR: &str = "HyperION Test";
/// Class category of audio components.
pub const AUDIO_MODULE_CLASS: &str = "Audio Module Class";
/// Class category of controllers.
pub const COMPONENT_CONTROLLER_CLASS: &str = "Component Controller Class";

/// Largest latency of the latency fixture.
pub const MAX_LATENCY: u32 = 8192;
/// Default latency of the latency fixture.
pub const DEFAULT_LATENCY: u32 = 64;
/// Tail of the sidechain fixture.
pub const SIDECHAIN_TAIL: u32 = 4800;
/// Output parameter ids the inspector writes the process context to (offset 0 each block).
pub mod ctx_ids {
    /// Tempo.
    pub const TEMPO: u32 = 1000;
    /// `projectTimeMusic`.
    pub const PPQ: u32 = 1001;
    /// `barPositionMusic`.
    pub const BAR: u32 = 1002;
    /// `cycleStartMusic`.
    pub const CYCLE_START: u32 = 1003;
    /// `cycleEndMusic`.
    pub const CYCLE_END: u32 = 1004;
    /// `state` flags.
    pub const STATE: u32 = 1005;
    /// Time signature numerator.
    pub const SIG_NUM: u32 = 1006;
    /// Time signature denominator.
    pub const SIG_DEN: u32 = 1007;
    /// `projectTimeSamples`.
    pub const SAMPLES: u32 = 1008;
    /// `continousTimeSamples`.
    pub const CONTINUOUS: u32 = 1009;
    /// Block size.
    pub const FRAMES: u32 = 1010;
    /// `ProcessData::processMode` (`kRealtime` 0, `kPrefetch` 1, `kOffline` 2).
    pub const MODE: u32 = 1011;
    /// How often `setProcessing(true)` ran (the host's DSP reset toggles it).
    pub const STARTS: u32 = 1012;
    /// Offset added to input parameter ids when the inspector echoes their points.
    pub const ECHO: u32 = 10_000;
}

/// Output parameter points `(id, value)` the inspector writes each block when it reports odd
/// values: one that is no number, one below and one above the normalized range.
pub const ODD_OUTPUT_VALUES: [(u32, f64); 3] = [(2000, f64::NAN), (2001, -3.0), (2002, 7.0)];

/// One exported class.
pub struct ClassEntry {
    /// Class id.
    pub cid: TUID,
    /// Name.
    pub name: &'static str,
    /// Category.
    pub category: &'static str,
    /// Sub-categories.
    pub sub_categories: &'static str,
}

/// Every class of the full fixture module, in factory order.
pub const CLASSES: [ClassEntry; 7] = [
    ClassEntry {
        cid: GAIN_CID,
        name: "HyperION Test Gain",
        category: AUDIO_MODULE_CLASS,
        sub_categories: "Fx|Dynamics",
    },
    ClassEntry {
        cid: LATENCY_CID,
        name: "HyperION Test Latency",
        category: AUDIO_MODULE_CLASS,
        sub_categories: "Fx|Delay",
    },
    ClassEntry {
        cid: LATENCY_CONTROLLER_CID,
        name: "HyperION Test Latency",
        category: COMPONENT_CONTROLLER_CLASS,
        sub_categories: "",
    },
    ClassEntry {
        cid: INSPECTOR_CID,
        name: "HyperION Test Inspector",
        category: AUDIO_MODULE_CLASS,
        sub_categories: "Instrument|Synth",
    },
    ClassEntry {
        cid: SIDECHAIN_CID,
        name: "HyperION Test Sidechain",
        category: AUDIO_MODULE_CLASS,
        sub_categories: "Fx|Mixer",
    },
    ClassEntry {
        cid: CRASH_CID,
        name: "HyperION Test Crash",
        category: AUDIO_MODULE_CLASS,
        sub_categories: "Fx",
    },
    ClassEntry {
        cid: MULTI_OUT_CID,
        name: "HyperION Test Multi Out",
        category: AUDIO_MODULE_CLASS,
        sub_categories: "Instrument|Synth",
    },
];

// ---------------------------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------------------------

/// Copies `src` into a NUL-terminated `char8` array.
pub fn copy_cstring(src: &str, dst: &mut [c_char]) {
    let n = src.len().min(dst.len().saturating_sub(1));
    for (d, s) in dst.iter_mut().zip(src.bytes().take(n)) {
        *d = s as c_char;
    }
    if let Some(end) = dst.get_mut(n) {
        *end = 0;
    }
}

/// Copies `src` into a NUL-terminated UTF-16 array.
pub fn copy_wstring(src: &str, dst: &mut [TChar]) {
    let mut n = 0;
    for (d, s) in dst.iter_mut().zip(src.encode_utf16()) {
        *d = s;
        n += 1;
    }
    let end = n.min(dst.len().saturating_sub(1));
    if let Some(e) = dst.get_mut(end) {
        *e = 0;
    }
}

fn read_all(stream: *mut IBStream) -> Vec<u8> {
    let mut out = Vec::new();
    // SAFETY: the host passes a valid stream or null.
    let Some(stream) = (unsafe { ComRef::from_raw(stream) }) else {
        return out;
    };
    let mut chunk = [0u8; 256];
    loop {
        let mut read = 0;
        // SAFETY: valid buffer of 256 bytes and out-pointer.
        let result = unsafe { stream.read(chunk.as_mut_ptr().cast(), 256, &raw mut read) };
        let n = usize::try_from(read).unwrap_or(0).min(chunk.len());
        out.extend_from_slice(&chunk[..n]);
        if result != kResultOk || n == 0 {
            break;
        }
    }
    out
}

fn write_all(stream: *mut IBStream, bytes: &[u8]) -> tresult {
    // SAFETY: the host passes a valid stream or null.
    let Some(stream) = (unsafe { ComRef::from_raw(stream) }) else {
        return kInvalidArgument;
    };
    let mut written = 0;
    // SAFETY: the buffer is valid for `len` bytes; the stream only reads it.
    let result = unsafe {
        stream.write(
            bytes.as_ptr().cast_mut().cast(),
            bytes.len() as int32,
            &raw mut written,
        )
    };
    if result == kResultOk && written as usize == bytes.len() {
        kResultOk
    } else {
        kResultFalse
    }
}

fn load_f64(a: &AtomicU64) -> f64 {
    f64::from_bits(a.load(Ordering::Relaxed))
}

fn store_f64(a: &AtomicU64, v: f64) {
    a.store(v.to_bits(), Ordering::Relaxed);
}

/// Automation points the gain reads per block and parameter (one per 32 frames of a 4096 block,
/// plus the block edges, with room to spare).
const GAIN_POINTS: usize = 256;

/// Reads all points of a queue into `out`; returns the number read.
fn queue_points(queue: &ComRef<'_, IParamValueQueue>, out: &mut [(int32, ParamValue)]) -> usize {
    // SAFETY: plain calls on a host queue during `process`.
    unsafe {
        let count = usize::try_from(queue.getPointCount())
            .unwrap_or(0)
            .min(out.len());
        for (i, slot) in out.iter_mut().enumerate().take(count) {
            let mut offset = 0;
            let mut value = 0.0;
            queue.getPoint(i as int32, &raw mut offset, &raw mut value);
            *slot = (offset, value);
        }
        count
    }
}

/// Appends a point to the host's output parameter changes.
fn add_output_point(changes: *mut IParameterChanges, id: ParamID, offset: int32, value: f64) {
    // SAFETY: the host passes valid output changes or null; the returned queue is owned by them.
    unsafe {
        let Some(changes) = ComRef::from_raw(changes) else {
            return;
        };
        let mut index = 0;
        let Some(queue) = ComRef::from_raw(changes.addParameterData(&raw const id, &raw mut index))
        else {
            return;
        };
        queue.addPoint(offset, value, &raw mut index);
    }
}

/// Channel pointer `c` of a bus (null if out of range).
fn channel(bus: &AudioBusBuffers, c: usize) -> *mut f32 {
    if c >= usize::try_from(bus.numChannels).unwrap_or(0) {
        return core::ptr::null_mut();
    }
    // SAFETY: the host provides `numChannels` channel pointers.
    unsafe { *bus.__field0.channelBuffers32.add(c) }
}

/// Buses of a process call as slices.
fn buses(data: &ProcessData) -> (&[AudioBusBuffers], &[AudioBusBuffers]) {
    let make = |ptr: *mut AudioBusBuffers, n: int32| -> &[AudioBusBuffers] {
        if ptr.is_null() || n <= 0 {
            &[]
        } else {
            // SAFETY: the host provides `n` buses.
            unsafe { core::slice::from_raw_parts(ptr, n as usize) }
        }
    };
    (
        make(data.inputs, data.numInputs),
        make(data.outputs, data.numOutputs),
    )
}

// ---------------------------------------------------------------------------------------------
// Plugin core shared by all classes
// ---------------------------------------------------------------------------------------------

/// Which fixture an object implements.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Gain effect.
    Gain,
    /// Latency effect (component or controller half).
    Latency,
    /// Inspector instrument.
    Inspector,
    /// Sidechain mixer.
    Sidechain,
    /// Crashing effect.
    Crash,
    /// Multi-output instrument.
    MultiOut,
}

/// Audio bus description.
#[derive(Clone, Copy)]
struct BusSpec {
    name: &'static str,
    main: bool,
    default: SpeakerArrangement,
    default_active: bool,
}

/// Parameter description.
#[derive(Clone, Copy)]
struct ParamSpec {
    id: ParamID,
    name: &'static str,
    steps: int32,
    default: f64,
    flags: int32,
}

const STEREO_IN: BusSpec = BusSpec {
    name: "Input",
    main: true,
    default: SpeakerArr::kStereo,
    default_active: true,
};
const STEREO_OUT: BusSpec = BusSpec {
    name: "Output",
    main: true,
    default: SpeakerArr::kStereo,
    default_active: true,
};
/// Auxiliary output of the inspector (multi-out instruments; off unless the host enables every
/// bus). Carries a constant [`AUX_LEVEL`].
const AUX_OUT: BusSpec = BusSpec {
    name: "Aux 1",
    main: false,
    default: SpeakerArr::kStereo,
    default_active: false,
};
/// What the inspector writes to its auxiliary output.
pub const AUX_LEVEL: f32 = 0.25;
/// Second auxiliary output of the multi-output instrument: mono, off unless the host enables
/// every bus.
const AUX2_MONO_OUT: BusSpec = BusSpec {
    name: "Aux 2",
    main: false,
    default: SpeakerArr::kMono,
    default_active: false,
};
/// What the multi-output instrument writes to every channel of its main, `Aux 1` and `Aux 2`
/// outputs.
pub const MULTI_OUT_LEVELS: [f32; 3] = [0.5, 0.25, 0.125];
const SIDECHAIN_IN: BusSpec = BusSpec {
    name: "Sidechain",
    main: false,
    default: SpeakerArr::kStereo,
    default_active: false,
};

const AUTOMATE: int32 = ParameterFlags_::kCanAutomate;

/// [`STEREO_IN`] / [`STEREO_OUT`] left inactive by default, as some plug-ins report their main
/// buses: the host has to activate them.
const STEREO_IN_OFF: BusSpec = BusSpec {
    default_active: false,
    ..STEREO_IN
};
const STEREO_OUT_OFF: BusSpec = BusSpec {
    default_active: false,
    ..STEREO_OUT
};

/// `true` when tests ask the gain effect for main buses that are inactive by default
/// (`HYPERION_TEST_VST3_SCAN=inactive-main`).
fn main_buses_off() -> bool {
    std::env::var("HYPERION_TEST_VST3_SCAN").is_ok_and(|v| v == "inactive-main")
}

fn bus_specs(kind: Kind) -> (&'static [BusSpec], &'static [BusSpec], int32, int32) {
    match kind {
        Kind::Gain if main_buses_off() => (&[STEREO_IN_OFF], &[STEREO_OUT_OFF], 0, 0),
        Kind::Gain | Kind::Latency | Kind::Crash => (&[STEREO_IN], &[STEREO_OUT], 0, 0),
        Kind::Inspector => (&[], &[STEREO_OUT, AUX_OUT], 1, 1),
        Kind::Sidechain => (&[STEREO_IN, SIDECHAIN_IN], &[STEREO_OUT], 0, 0),
        Kind::MultiOut => (&[], &[STEREO_OUT, AUX_OUT, AUX2_MONO_OUT], 1, 0),
    }
}

fn param_specs(kind: Kind, controller_half: bool) -> &'static [ParamSpec] {
    const GAIN: [ParamSpec; 2] = [
        ParamSpec {
            id: 0,
            name: "Gain",
            steps: 0,
            default: 1.0,
            flags: AUTOMATE,
        },
        ParamSpec {
            id: 1,
            name: "Bypass",
            steps: 1,
            default: 0.0,
            flags: AUTOMATE | ParameterFlags_::kIsBypass,
        },
    ];
    const LATENCY: [ParamSpec; 2] = [
        ParamSpec {
            id: 0,
            name: "Latency",
            steps: 0,
            default: DEFAULT_LATENCY as f64 / MAX_LATENCY as f64,
            // A continuous parameter flagged as a list, as some shipping plug-ins do.
            flags: ParameterFlags_::kIsList,
        },
        ParamSpec {
            id: 1,
            name: "Connected",
            steps: 1,
            default: 0.0,
            flags: ParameterFlags_::kIsReadOnly,
        },
    ];
    const INSPECTOR: [ParamSpec; 6] = [
        ParamSpec {
            id: 0,
            name: "Level",
            steps: 0,
            default: 0.5,
            flags: AUTOMATE,
        },
        ParamSpec {
            id: 5,
            name: "Mod",
            steps: 0,
            default: 0.0,
            flags: AUTOMATE,
        },
        ParamSpec {
            id: 6,
            name: "Bend",
            steps: 0,
            default: 0.5,
            flags: AUTOMATE,
        },
        ParamSpec {
            id: PROGRAM_PARAM,
            name: "Program",
            steps: PROGRAMS.len() as int32 - 1,
            default: 0.0,
            flags: ParameterFlags_::kIsProgramChange | ParameterFlags_::kIsList,
        },
        ParamSpec {
            id: TOUCH_PARAM,
            name: "Touch",
            steps: 0,
            default: 0.0,
            flags: 0,
        },
        ParamSpec {
            id: RENAME_PARAM,
            name: "Rename",
            steps: 1,
            default: 0.0,
            flags: 0,
        },
    ];
    match (kind, controller_half) {
        (Kind::Gain, _) => &GAIN,
        (Kind::Latency, true) => &LATENCY,
        (Kind::Inspector, _) => &INSPECTOR,
        _ => &[],
    }
}

/// Program-change parameter of the inspector (root unit).
const PROGRAM_PARAM: ParamID = 7;
/// Inspector: setting it moves `Level` the way the plugin's own UI would, as a full gesture
/// through the component handler (`beginEdit`, `performEdit`, `endEdit`).
const TOUCH_PARAM: ParamID = 8;
/// Inspector: set to 1, `Level` is renamed "Level B" and the host is told
/// (`restartComponent(kParamTitlesChanged)`).
const RENAME_PARAM: ParamID = 9;
/// The inspector's program list id.
const PROGRAM_LIST: ProgramListID = 1;
/// The inspector's programs and the `Level` value each sets.
const PROGRAMS: [(&str, f64); 3] = [("Init", 0.5), ("Bright", 0.8), ("Dark", 0.2)];

/// State of one fixture object.
pub struct Core {
    kind: Kind,
    controller_half: bool,
    inputs: &'static [BusSpec],
    outputs: &'static [BusSpec],
    event_inputs: int32,
    event_outputs: int32,
    params: &'static [ParamSpec],
    values: Vec<AtomicU64>,
    /// The component's own copy of the values ([`Core::with_split_state`]): changed only by
    /// the parameter changes of a processed block and by `IComponent::setState`, and what
    /// `IComponent::getState` writes, as in plug-ins whose DSP and controller are apart.
    /// `None`: one store for both halves.
    dsp: Option<Vec<AtomicU64>>,
    arrangements: Mutex<(Vec<SpeakerArrangement>, Vec<SpeakerArrangement>)>,
    active_inputs: Mutex<Vec<bool>>,
    ui_state: Mutex<Vec<u8>>,
    latency: AtomicU32,
    /// `setProcessing(true)` calls so far.
    starts: AtomicU32,
    delay: Mutex<(Vec<Vec<f32>>, usize)>,
    host: Mutex<Option<ComPtr<IHostApplication>>>,
    peer: Mutex<Option<ComPtr<IConnectionPoint>>>,
    handler: Mutex<Option<ComPtr<IComponentHandler>>>,
    /// `Level` was renamed (inspector, [`RENAME_PARAM`]).
    renamed: std::sync::atomic::AtomicBool,
    connected: AtomicBool,
    /// [`odd_from_env`] when the object was made.
    odd: String,
}

/// Sleeps for the milliseconds the environment variable `name` holds, if any (tests of a slow
/// plug-in lifecycle: `initialize`, `setActive`, `terminate`).
pub fn sleep_from_env(name: &str) {
    if let Some(ms) = std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok()) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

/// Faults when `HYPERION_TEST_VST3_FAULT` names `point` (host crash-shield tests). Points: the
/// module entries (`init`, `factory`, `exit`, `release`) and calls the host makes while it
/// creates an instance (`controller-class-id`, `set-handler`, `bus-count`, `arrangements`,
/// `component-get-state`, `midi-map`, `parameter-count`).
pub fn fault_at(point: &str) {
    if std::env::var("HYPERION_TEST_VST3_FAULT").is_ok_and(|v| v == point) {
        crash();
    }
}

/// What a new object reports wrongly (`HYPERION_TEST_VST3_ODD`): `counts` (buses, parameters,
/// units, programs), `values` (parameter values that are no numbers or out of range), `latency`,
/// or `refuse-layout` (every layout is refused and kept all the same). `no-state` (the component
/// gives no state) counts from the moment it is set.
fn odd_from_env() -> String {
    std::env::var("HYPERION_TEST_VST3_ODD").unwrap_or_default()
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ---------------------------------------------------------------------------------------------
// Editor view (gain fixture)
// ---------------------------------------------------------------------------------------------

/// Default logical editor size of the gain fixture.
pub const VIEW_SIZE: (i32, i32) = (400, 300);
/// Smallest logical editor size the gain fixture accepts.
pub const VIEW_MIN: (i32, i32) = (200, 150);

/// Window system type this platform's view accepts.
const PLATFORM_TYPE: &CStr = if cfg!(target_os = "windows") {
    c"HWND"
} else if cfg!(target_os = "macos") {
    c"NSView"
} else {
    c"X11EmbedWindowID"
};

/// Logical size to view units (physical pixels except on macOS).
fn physical(logical: i32, scale: f32) -> i32 {
    if cfg!(target_os = "macos") {
        logical
    } else {
        (logical as f32 * scale).round() as i32
    }
}

/// View units to logical size.
fn logical(units: i32, scale: f32) -> i32 {
    if cfg!(target_os = "macos") {
        units
    } else {
        (units as f32 / scale).round() as i32
    }
}

/// The gain fixture's editor view.
pub struct TestView {
    /// This object's own `IPlugView` pointer (not owned), passed to `IPlugFrame::resizeView`.
    this: AtomicUsize,
    parent: AtomicUsize,
    frame: Mutex<Option<ComPtr<IPlugFrame>>>,
    /// Current size in view units.
    size: Mutex<(i32, i32)>,
    scale: Mutex<f32>,
}

impl vst3::Class for TestView {
    type Interfaces = (IPlugView, IPlugViewContentScaleSupport);
}

impl TestView {
    fn create() -> *mut IPlugView {
        let view = vst3::ComWrapper::new(TestView {
            this: AtomicUsize::new(0),
            parent: AtomicUsize::new(0),
            frame: Mutex::new(None),
            size: Mutex::new(VIEW_SIZE),
            scale: Mutex::new(1.0),
        });
        let Some(ptr) = view.to_com_ptr::<IPlugView>() else {
            return core::ptr::null_mut();
        };
        view.this.store(ptr.as_ptr() as usize, Ordering::Release);
        ptr.into_raw()
    }
}

/// Waits as the file named by the environment variable `variable` says: `once <ms>` (cold files:
/// the first process that comes waits and removes the file, the later ones find it warm) or
/// `always <ms>` (the plug-in's own slow work). No variable or no file: no wait.
pub fn wait_while_cold(variable: &str) {
    let Some(file) = std::env::var_os(variable) else {
        return;
    };
    let text = std::fs::read_to_string(&file).unwrap_or_default();
    #[cfg(windows)]
    if text.trim() == "dialog" {
        // Asked once per machine, as a licence dialog: whoever comes next finds it answered.
        let _ = std::fs::remove_file(&file);
        #[link(name = "user32")]
        unsafe extern "system" {
            fn MessageBoxW(
                owner: *mut c_void,
                text: *const u16,
                caption: *const u16,
                kind: u32,
            ) -> i32;
        }
        let words = "Licence\0".encode_utf16().collect::<Vec<_>>();
        // SAFETY: a plain modal message box with a NUL-terminated text that outlives the call.
        unsafe { MessageBoxW(core::ptr::null_mut(), words.as_ptr(), words.as_ptr(), 0) };
        return;
    }
    let mut words = text.split_whitespace();
    let (Some(when), Some(ms)) = (words.next(), words.next().and_then(|ms| ms.parse().ok())) else {
        return;
    };
    std::thread::sleep(std::time::Duration::from_millis(ms));
    if when == "once" {
        let _ = std::fs::remove_file(&file);
    }
}

impl IPlugViewTrait for TestView {
    unsafe fn isPlatformTypeSupported(&self, kind: FIDString) -> tresult {
        if kind.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: the host passes a NUL-terminated string.
        if unsafe { CStr::from_ptr(kind) } == PLATFORM_TYPE {
            kResultTrue
        } else {
            kResultFalse
        }
    }

    unsafe fn attached(&self, parent: *mut c_void, kind: FIDString) -> tresult {
        wait_while_cold("HYPERION_TEST_VST3_COLD_EDITOR_FILE");
        // SAFETY: forwarded host string.
        if parent.is_null() || unsafe { self.isPlatformTypeSupported(kind) } != kResultTrue {
            return kResultFalse;
        }
        if self
            .parent
            .compare_exchange(0, parent as usize, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return kResultFalse;
        }
        kResultOk
    }

    unsafe fn removed(&self) -> tresult {
        if self.parent.swap(0, Ordering::AcqRel) == 0 {
            kResultFalse
        } else {
            kResultOk
        }
    }

    unsafe fn onWheel(&self, distance: f32) -> tresult {
        // Turns away from the user are used, the others are left to the host, so a test sees
        // both answers and that the distance arrived.
        if distance > 0.0 {
            kResultTrue
        } else {
            kResultFalse
        }
    }

    unsafe fn onKeyDown(&self, key: char16, code: int16, modifiers: int16) -> tresult {
        // The view "types" the letter A and uses Shift+F1; everything else (Space included) is
        // left to the host.
        let letter = key == u16::from(b'a') || key == u16::from(b'A');
        if (letter && code == 0) || (code == 40 && modifiers == 1) {
            kResultTrue
        } else {
            kResultFalse
        }
    }

    unsafe fn onKeyUp(&self, _key: char16, _code: int16, _modifiers: int16) -> tresult {
        kResultFalse
    }

    unsafe fn getSize(&self, size: *mut ViewRect) -> tresult {
        if size.is_null() {
            return kInvalidArgument;
        }
        let (width, height) = *lock(&self.size);
        // SAFETY: valid out-pointer from the host.
        unsafe {
            *size = ViewRect {
                left: 0,
                top: 0,
                right: width,
                bottom: height,
            };
        }
        kResultOk
    }

    unsafe fn onSize(&self, new_size: *mut ViewRect) -> tresult {
        if new_size.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: valid rectangle from the host.
        let rect = unsafe { *new_size };
        *lock(&self.size) = (rect.right - rect.left, rect.bottom - rect.top);
        kResultOk
    }

    unsafe fn onFocus(&self, _state: TBool) -> tresult {
        kResultOk
    }

    unsafe fn setFrame(&self, frame: *mut IPlugFrame) -> tresult {
        // SAFETY: the host passes its frame or null.
        *lock(&self.frame) = unsafe { ComRef::from_raw(frame) }.map(|f| f.to_com_ptr());
        kResultOk
    }

    unsafe fn canResize(&self) -> tresult {
        kResultTrue
    }

    unsafe fn checkSizeConstraint(&self, rect: *mut ViewRect) -> tresult {
        if rect.is_null() {
            return kInvalidArgument;
        }
        let scale = *lock(&self.scale);
        // SAFETY: valid in/out rectangle from the host.
        let rect = unsafe { &mut *rect };
        rect.right = rect.right.max(rect.left + physical(VIEW_MIN.0, scale));
        rect.bottom = rect.bottom.max(rect.top + physical(VIEW_MIN.1, scale));
        kResultOk
    }
}

impl IPlugViewContentScaleSupportTrait for TestView {
    unsafe fn setContentScaleFactor(&self, factor: f32) -> tresult {
        if !(factor.is_finite() && factor > 0.0) {
            return kInvalidArgument;
        }
        let old = core::mem::replace(&mut *lock(&self.scale), factor);
        let (width, height) = *lock(&self.size);
        let mut rect = ViewRect {
            left: 0,
            top: 0,
            right: physical(logical(width, old), factor),
            bottom: physical(logical(height, old), factor),
        };
        let frame = lock(&self.frame).clone();
        if let Some(frame) = frame {
            let this = self.this.load(Ordering::Acquire) as *mut IPlugView;
            // SAFETY: `this` is this live view; no lock is held while the host answers with
            // `onSize`.
            unsafe { frame.resizeView(this, &raw mut rect) };
        }
        kResultOk
    }
}

impl Core {
    /// A fixture object of `kind`; `controller_half` selects the separate controller class.
    pub fn new(kind: Kind, controller_half: bool) -> Self {
        let (inputs, outputs, event_inputs, event_outputs) = bus_specs(kind);
        let params = param_specs(kind, controller_half);
        let ui = match kind {
            Kind::Gain => b"gain-ui".to_vec(),
            Kind::Latency => b"latency-ui".to_vec(),
            Kind::Inspector => b"inspector-ui".to_vec(),
            _ => Vec::new(),
        };
        Self {
            kind,
            controller_half,
            inputs,
            outputs,
            event_inputs,
            event_outputs,
            params,
            values: params
                .iter()
                .map(|p| AtomicU64::new(p.default.to_bits()))
                .collect(),
            dsp: None,
            arrangements: Mutex::new((
                inputs.iter().map(|b| b.default).collect(),
                outputs.iter().map(|b| b.default).collect(),
            )),
            active_inputs: Mutex::new(inputs.iter().map(|b| b.default_active).collect()),
            ui_state: Mutex::new(ui),
            latency: AtomicU32::new(DEFAULT_LATENCY),
            starts: AtomicU32::new(0),
            delay: Mutex::new((Vec::new(), 0)),
            host: Mutex::new(None),
            peer: Mutex::new(None),
            handler: Mutex::new(None),
            renamed: std::sync::atomic::AtomicBool::new(false),
            connected: AtomicBool::new(false),
            odd: odd_from_env(),
        }
    }

    /// `IEditController::createView`: the gain fixture has an editor, the others none.
    pub fn create_view(&self, name: vst3::Steinberg::FIDString) -> *mut vst3::Steinberg::IPlugView {
        if self.kind != Kind::Gain || name.is_null() {
            return core::ptr::null_mut();
        }
        // SAFETY: the host passes a NUL-terminated view type.
        if unsafe { CStr::from_ptr(name) } != c"editor" {
            return core::ptr::null_mut();
        }
        TestView::create()
    }

    fn value(&self, id: ParamID) -> Option<&AtomicU64> {
        self.params
            .iter()
            .position(|p| p.id == id)
            .map(|i| &self.values[i])
    }

    /// The component keeps its own values: a controller edit reaches its state only through
    /// a processed block's parameter changes (gain fixture of `hyperion_test_vst3_split`).
    pub fn with_split_state(mut self) -> Self {
        self.dsp = Some(
            self.params
                .iter()
                .map(|p| AtomicU64::new(p.default.to_bits()))
                .collect(),
        );
        self
    }

    /// The values the component processes with and saves.
    fn component_values(&self) -> &[AtomicU64] {
        self.dsp.as_deref().unwrap_or(&self.values)
    }

    fn component_state(&self) -> Vec<u8> {
        match self.kind {
            Kind::Latency => self.latency.load(Ordering::Relaxed).to_le_bytes().to_vec(),
            _ => self
                .component_values()
                .iter()
                .flat_map(|v| v.load(Ordering::Relaxed).to_le_bytes())
                .collect(),
        }
    }

    /// `IComponent::setState` (`controller` false) or `IEditController::setComponentState`
    /// (`controller` true: the controller's values).
    fn apply_component_state(&self, bytes: &[u8], controller: bool) -> bool {
        let values = if controller {
            &self.values[..]
        } else {
            self.component_values()
        };
        match self.kind {
            Kind::Latency => {
                let Some(raw) = bytes.get(..4) else {
                    return false;
                };
                let mut b = [0u8; 4];
                b.copy_from_slice(raw);
                let latency = u32::from_le_bytes(b).min(MAX_LATENCY);
                if self.controller_half {
                    if let Some(v) = self.value(0) {
                        store_f64(v, f64::from(latency) / f64::from(MAX_LATENCY));
                    }
                } else {
                    self.latency.store(latency, Ordering::Relaxed);
                }
                true
            }
            _ => {
                if bytes.len() != values.len() * 8 {
                    return false;
                }
                for (v, chunk) in values.iter().zip(bytes.chunks_exact(8)) {
                    let mut b = [0u8; 8];
                    b.copy_from_slice(chunk);
                    v.store(u64::from_le_bytes(b), Ordering::Relaxed);
                }
                true
            }
        }
    }

    // --- messaging (latency fixture) ---------------------------------------------------------

    fn send(&self, id: &CStr, attribute: &CStr, value: i64) {
        let host = lock(&self.host).clone();
        let peer = lock(&self.peer).clone();
        let (Some(host), Some(peer)) = (host, peer) else {
            return;
        };
        let mut iid: TUID = IMessage::IID.map(|b| b as c_char);
        let mut obj: *mut c_void = core::ptr::null_mut();
        // SAFETY: valid ids and out-pointer; the created message is adopted by `ComPtr`.
        unsafe {
            let iid_ptr: *mut TUID = &raw mut iid;
            if host.createInstance(iid_ptr, iid_ptr, &raw mut obj) != kResultOk {
                return;
            }
            let Some(message) = ComPtr::from_raw(obj.cast::<IMessage>()) else {
                return;
            };
            message.setMessageID(id.as_ptr());
            if let Some(attributes) = ComRef::from_raw(message.getAttributes()) {
                attributes.setInt(attribute.as_ptr(), value);
            }
            peer.notify(message.as_ptr());
        }
    }

    fn receive(&self, message: *mut IMessage) -> tresult {
        // SAFETY: the peer passes a valid message for the duration of the call.
        unsafe {
            let Some(message) = ComRef::from_raw(message) else {
                return kInvalidArgument;
            };
            let id = message.getMessageID();
            if id.is_null() {
                return kInvalidArgument;
            }
            let id = CStr::from_ptr(id);
            let mut value: i64 = 0;
            if let Some(attributes) = ComRef::from_raw(message.getAttributes()) {
                attributes.getInt(c"samples".as_ptr(), &raw mut value);
            }
            let samples = u32::try_from(value).unwrap_or(0).min(MAX_LATENCY);
            match id.to_bytes() {
                b"hello" => {
                    self.connected.store(true, Ordering::Relaxed);
                    if let Some(v) = self.value(1) {
                        store_f64(v, 1.0);
                    }
                }
                // Controller -> component.
                b"setLatency" => self.latency.store(samples, Ordering::Relaxed),
                // Component -> controller (after a state change).
                b"latency" => {
                    if let Some(v) = self.value(0) {
                        store_f64(v, f64::from(samples) / f64::from(MAX_LATENCY));
                    }
                    self.restart(RestartFlags_::kLatencyChanged);
                }
                _ => return kResultFalse,
            }
        }
        kResultOk
    }

    fn restart(&self, flags: int32) {
        if let Some(handler) = lock(&self.handler).clone() {
            // SAFETY: the host's handler is valid while installed.
            unsafe { handler.restartComponent(flags) };
        }
    }

    // --- IPluginBase ----------------------------------------------------------------------------

    /// `IPluginBase::initialize`.
    pub fn initialize(&self, context: *mut FUnknown) -> tresult {
        sleep_from_env("HYPERION_TEST_VST3_INITIALIZE_SLEEP_MS");
        // SAFETY: the host passes its context or null.
        let host = unsafe { ComRef::from_raw(context) }.and_then(|c| c.cast::<IHostApplication>());
        *lock(&self.host) = host;
        kResultOk
    }

    /// `IPluginBase::terminate`.
    pub fn terminate(&self) -> tresult {
        sleep_from_env("HYPERION_TEST_VST3_TERMINATE_SLEEP_MS");
        *lock(&self.host) = None;
        *lock(&self.peer) = None;
        *lock(&self.handler) = None;
        kResultOk
    }

    // --- IConnectionPoint -----------------------------------------------------------------------

    /// `IConnectionPoint::connect`.
    pub fn connect(&self, other: *mut IConnectionPoint) -> tresult {
        // SAFETY: the host passes the peer's connection point.
        let Some(peer) = (unsafe { ComRef::from_raw(other) }) else {
            return kInvalidArgument;
        };
        *lock(&self.peer) = Some(peer.to_com_ptr());
        if !self.controller_half {
            self.send(c"hello", c"samples", 0);
        }
        kResultOk
    }

    /// `IConnectionPoint::disconnect`.
    pub fn disconnect(&self) -> tresult {
        *lock(&self.peer) = None;
        kResultOk
    }

    /// `IConnectionPoint::notify`.
    pub fn notify(&self, message: *mut IMessage) -> tresult {
        self.receive(message)
    }

    // --- IComponent -----------------------------------------------------------------------------

    /// `IComponent::getControllerClassId`.
    pub fn controller_class_id(&self, class_id: *mut TUID) -> tresult {
        fault_at("controller-class-id");
        if self.kind != Kind::Latency || class_id.is_null() {
            return kResultFalse;
        }
        // SAFETY: valid out-pointer.
        unsafe { *class_id = LATENCY_CONTROLLER_CID };
        kResultOk
    }

    /// `IComponent::getBusCount`.
    pub fn bus_count(&self, media: int32, dir: int32) -> int32 {
        fault_at("bus-count");
        if self.odd == "counts" {
            return 5000;
        }
        let input = dir == BusDirections_::kInput as int32;
        if media == MediaTypes_::kAudio as int32 {
            if input {
                self.inputs.len() as int32
            } else {
                self.outputs.len() as int32
            }
        } else if media == MediaTypes_::kEvent as int32 {
            if input {
                self.event_inputs
            } else {
                self.event_outputs
            }
        } else {
            0
        }
    }

    /// `IComponent::getBusInfo`.
    pub fn bus_info(&self, media: int32, dir: int32, index: int32, info: *mut BusInfo) -> tresult {
        if info.is_null() || index < 0 {
            return kInvalidArgument;
        }
        let input = dir == BusDirections_::kInput as int32;
        // SAFETY: valid out-pointer.
        let info = unsafe { &mut *info };
        let i = index as usize;
        info.mediaType = media;
        info.direction = dir;
        if media == MediaTypes_::kAudio as int32 {
            let specs = if input { self.inputs } else { self.outputs };
            let Some(spec) = specs.get(i) else {
                return kInvalidArgument;
            };
            let arrangements = lock(&self.arrangements);
            let arr = if input {
                arrangements.0[i]
            } else {
                arrangements.1[i]
            };
            info.channelCount = arr.count_ones() as int32;
            copy_wstring(spec.name, &mut info.name);
            info.busType = if spec.main {
                BusTypes_::kMain as int32
            } else {
                BusTypes_::kAux as int32
            };
            info.flags = if spec.default_active {
                BusFlags_::kDefaultActive as u32
            } else {
                0
            };
            kResultOk
        } else if media == MediaTypes_::kEvent as int32 {
            let count = if input {
                self.event_inputs
            } else {
                self.event_outputs
            };
            if index >= count {
                return kInvalidArgument;
            }
            info.channelCount = 16;
            copy_wstring(
                if input { "Events In" } else { "Events Out" },
                &mut info.name,
            );
            info.busType = BusTypes_::kMain as int32;
            info.flags = BusFlags_::kDefaultActive as u32;
            kResultOk
        } else {
            kInvalidArgument
        }
    }

    /// `IComponent::activateBus`.
    pub fn activate_bus(&self, media: int32, dir: int32, index: int32, state: TBool) -> tresult {
        if media == MediaTypes_::kAudio as int32
            && dir == BusDirections_::kInput as int32
            && let Some(slot) = lock(&self.active_inputs).get_mut(index.max(0) as usize)
        {
            *slot = state != 0;
        }
        kResultOk
    }

    /// `IComponent::setState`.
    pub fn set_component_state(&self, stream: *mut IBStream) -> tresult {
        let bytes = read_all(stream);
        if !self.apply_component_state(&bytes, false) {
            return kResultFalse;
        }
        if self.kind == Kind::Latency && !self.controller_half {
            let latency = self.latency.load(Ordering::Relaxed);
            self.send(c"latency", c"samples", i64::from(latency));
        }
        kResultOk
    }

    /// `IComponent::getState`.
    pub fn get_component_state(&self, stream: *mut IBStream) -> tresult {
        fault_at("component-get-state");
        if odd_from_env() == "no-state" {
            return kResultFalse;
        }
        write_all(stream, &self.component_state())
    }

    // --- IAudioProcessor ------------------------------------------------------------------------

    /// `IAudioProcessor::setBusArrangements`.
    pub fn set_arrangements(
        &self,
        inputs: *mut SpeakerArrangement,
        num_ins: int32,
        outputs: *mut SpeakerArrangement,
        num_outs: int32,
    ) -> tresult {
        fault_at("arrangements");
        if num_ins as usize != self.inputs.len() || num_outs as usize != self.outputs.len() {
            return kResultFalse;
        }
        let read = |ptr: *mut SpeakerArrangement, n: int32| -> Vec<SpeakerArrangement> {
            if ptr.is_null() || n <= 0 {
                Vec::new()
            } else {
                // SAFETY: the host passes `n` arrangements.
                unsafe { core::slice::from_raw_parts(ptr, n as usize) }.to_vec()
            }
        };
        let ins = read(inputs, num_ins);
        let outs = read(outputs, num_outs);
        if self.odd == "refuse-layout" {
            *lock(&self.arrangements) = (ins, outs);
            return kResultFalse;
        }
        let channels = |a: SpeakerArrangement| a.count_ones();
        let accepted = match self.kind {
            // Any channel count up to 8 with in == out.
            Kind::Gain => {
                let (i, o) = (channels(ins[0]), channels(outs[0]));
                i == o && (1..=8).contains(&i)
            }
            Kind::Inspector | Kind::MultiOut => outs[0] == SpeakerArr::kStereo,
            // Main mono or stereo with in == out; sidechain mono or stereo.
            Kind::Sidechain => {
                let (i, o, s) = (channels(ins[0]), channels(outs[0]), channels(ins[1]));
                i == o && (1..=2).contains(&i) && (1..=2).contains(&s)
            }
            Kind::Latency | Kind::Crash => {
                ins[0] == SpeakerArr::kStereo && outs[0] == SpeakerArr::kStereo
            }
        };
        if !accepted {
            return kResultFalse;
        }
        *lock(&self.arrangements) = (ins, outs);
        kResultTrue
    }

    /// `IAudioProcessor::getBusArrangement`.
    pub fn arrangement(&self, dir: int32, index: int32, arr: *mut SpeakerArrangement) -> tresult {
        let arrangements = lock(&self.arrangements);
        let list = if dir == BusDirections_::kInput as int32 {
            &arrangements.0
        } else {
            &arrangements.1
        };
        match list.get(index.max(0) as usize) {
            Some(a) if !arr.is_null() => {
                // SAFETY: valid out-pointer.
                unsafe { *arr = *a };
                kResultOk
            }
            _ => kInvalidArgument,
        }
    }

    /// `IAudioProcessor::getLatencySamples`.
    pub fn latency_samples(&self) -> u32 {
        if self.odd == "latency" {
            return u32::MAX;
        }
        if self.kind == Kind::Latency {
            self.latency.load(Ordering::Relaxed)
        } else {
            0
        }
    }

    /// `IAudioProcessor::getTailSamples`.
    pub fn tail_samples(&self) -> u32 {
        match self.kind {
            Kind::Inspector => kInfiniteTail,
            Kind::Sidechain => SIDECHAIN_TAIL,
            _ => 0,
        }
    }

    /// `IAudioProcessor::setupProcessing`.
    pub fn setup(&self, setup: *mut ProcessSetup) -> tresult {
        if setup.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: valid pointer from the host.
        let setup = unsafe { *setup };
        if self.kind == Kind::Latency {
            let len = MAX_LATENCY as usize + setup.maxSamplesPerBlock.max(1) as usize + 1;
            *lock(&self.delay) = (vec![vec![0.0; len]; 2], 0);
        }
        kResultOk
    }

    /// `IAudioProcessor::setProcessing`: resets DSP state when processing starts.
    pub fn set_processing(&self, state: TBool) -> tresult {
        if state != 0 {
            self.starts.fetch_add(1, Ordering::Relaxed);
            let mut delay = lock(&self.delay);
            for line in &mut delay.0 {
                line.fill(0.0);
            }
            delay.1 = 0;
        }
        kResultOk
    }

    /// `IAudioProcessor::process`.
    pub fn process(&self, data: *mut ProcessData) -> tresult {
        if data.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: valid process data for the duration of the call.
        let data = unsafe { &*data };
        match self.kind {
            Kind::Gain => self.process_gain(data),
            Kind::Latency => self.process_latency(data),
            Kind::Inspector => self.process_inspector(data),
            Kind::Sidechain => self.process_sidechain(data),
            Kind::Crash => crash(),
            Kind::MultiOut => self.process_multi_out(data),
        }
        kResultOk
    }

    /// Every channel of output bus `b` is [`MULTI_OUT_LEVELS`]`[b]`.
    fn process_multi_out(&self, data: &ProcessData) {
        let frames = data.numSamples.max(0) as usize;
        let (_, outs) = buses(data);
        for (bus, level) in outs.iter().zip(MULTI_OUT_LEVELS) {
            for c in 0..bus.numChannels.max(0) as usize {
                let ch = channel(bus, c);
                if !ch.is_null() {
                    // SAFETY: the host's channel holds `numSamples` samples.
                    unsafe { core::slice::from_raw_parts_mut(ch, frames) }.fill(level);
                }
            }
        }
    }

    fn process_gain(&self, data: &ProcessData) {
        let values = self.component_values();
        let mut points = [(0, 0.0); GAIN_POINTS];
        let mut count = 0;
        // SAFETY: valid input changes or null.
        if let Some(changes) = unsafe { ComRef::from_raw(data.inputParameterChanges) } {
            // SAFETY: plain calls on host objects during `process`.
            unsafe {
                for q in 0..changes.getParameterCount() {
                    let Some(queue) = ComRef::from_raw(changes.getParameterData(q)) else {
                        continue;
                    };
                    match queue.getParameterId() {
                        0 => count = queue_points(&queue, &mut points),
                        1 => {
                            let mut tmp = [(0, 0.0); 64];
                            let n = queue_points(&queue, &mut tmp);
                            if n > 0 {
                                store_f64(&values[1], tmp[n - 1].1);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        let (ins, outs) = buses(data);
        let (Some(input), Some(output)) = (ins.first(), outs.first()) else {
            return;
        };
        let frames = data.numSamples.max(0) as usize;
        let bypassed = load_f64(&values[1]) >= 0.5;
        let start_gain = load_f64(&values[0]);
        // The effect writes the channels of its own arrangement, whatever the host sends.
        let own = lock(&self.arrangements)
            .1
            .first()
            .map_or(0, |a| a.count_ones() as usize);
        for c in 0..own.min(output.numChannels.max(0) as usize) {
            let out = channel(output, c);
            let inp = channel(input, c);
            if out.is_null() {
                continue;
            }
            let mut gain = start_gain;
            let mut next = 0;
            for i in 0..frames {
                while next < count && points[next].0 as usize <= i {
                    gain = points[next].1;
                    next += 1;
                }
                let x = if inp.is_null() {
                    0.0
                } else {
                    // SAFETY: `i < numSamples` within the host's channel.
                    unsafe { *inp.add(i) }
                };
                let g = if bypassed { 1.0 } else { gain as f32 };
                // SAFETY: as above.
                unsafe { *out.add(i) = x * g };
            }
        }
        if count > 0 {
            store_f64(&values[0], points[count - 1].1);
        }
    }

    fn process_latency(&self, data: &ProcessData) {
        let (ins, outs) = buses(data);
        let (Some(input), Some(output)) = (ins.first(), outs.first()) else {
            return;
        };
        let frames = data.numSamples.max(0) as usize;
        let latency = self.latency.load(Ordering::Relaxed) as usize;
        let mut delay = lock(&self.delay);
        let (lines, write) = &mut *delay;
        let start = *write;
        for (c, line) in lines.iter_mut().enumerate() {
            let (inp, out) = (channel(input, c), channel(output, c));
            if line.is_empty() || out.is_null() {
                continue;
            }
            let len = line.len();
            let mut w = start;
            for i in 0..frames {
                // SAFETY: `i < numSamples` within the host's channels (read before write: in place).
                let x = if inp.is_null() {
                    0.0
                } else {
                    // SAFETY: as above.
                    unsafe { *inp.add(i) }
                };
                line[w] = x;
                let r = (w + len - latency) % len;
                // SAFETY: as above.
                unsafe { *out.add(i) = line[r] };
                w = (w + 1) % len;
            }
            *write = w;
        }
    }

    fn process_inspector(&self, data: &ProcessData) {
        let frames = data.numSamples.max(0) as usize;
        let (_, outs) = buses(data);
        let out0 = outs
            .first()
            .map_or(core::ptr::null_mut(), |b| channel(b, 0));
        let out1 = outs
            .first()
            .map_or(core::ptr::null_mut(), |b| channel(b, 1));
        for ch in [out0, out1] {
            if !ch.is_null() {
                // SAFETY: the host's channel holds `numSamples` samples.
                unsafe { core::slice::from_raw_parts_mut(ch, frames) }.fill(0.0);
            }
        }
        if let Some(aux) = outs.get(1) {
            for c in 0..aux.numChannels.max(0) as usize {
                let ch = channel(aux, c);
                if !ch.is_null() {
                    // SAFETY: as above.
                    unsafe { core::slice::from_raw_parts_mut(ch, frames) }.fill(AUX_LEVEL);
                }
            }
        }
        // Events: echo every event and mark note-ons in the audio.
        // SAFETY: valid event lists or null; plain calls during `process`.
        unsafe {
            if let Some(events) = ComRef::<IEventList>::from_raw(data.inputEvents) {
                let output = ComRef::<IEventList>::from_raw(data.outputEvents);
                for i in 0..events.getEventCount() {
                    let mut e = core::mem::zeroed();
                    if events.getEvent(i, &raw mut e) != kResultOk {
                        continue;
                    }
                    if e.r#type == vst3::Steinberg::Vst::Event_::EventTypes_::kNoteOnEvent as u16 {
                        let offset = e.sampleOffset.max(0) as usize;
                        if offset < frames && !out0.is_null() {
                            *out0.add(offset) = e.__field0.noteOn.velocity;
                        }
                    }
                    if let Some(output) = &output {
                        output.addEvent(&raw mut e);
                    }
                }
            }
        }
        // Parameters: echo every point under id + ECHO.
        // SAFETY: valid input changes or null; plain calls during `process`.
        unsafe {
            if let Some(changes) = ComRef::from_raw(data.inputParameterChanges) {
                for q in 0..changes.getParameterCount() {
                    let Some(queue) = ComRef::from_raw(changes.getParameterData(q)) else {
                        continue;
                    };
                    let id = queue.getParameterId();
                    let mut points = [(0, 0.0); 64];
                    let n = queue_points(&queue, &mut points);
                    for &(offset, value) in &points[..n] {
                        add_output_point(
                            data.outputParameterChanges,
                            id + ctx_ids::ECHO,
                            offset,
                            value,
                        );
                    }
                    if n > 0
                        && let Some(v) = self.value(id)
                    {
                        store_f64(v, points[n - 1].1);
                    }
                }
            }
        }
        // Context.
        let out = data.outputParameterChanges;
        if self.odd == "values" {
            for (id, value) in ODD_OUTPUT_VALUES {
                add_output_point(out, id, 0, value);
            }
        }
        add_output_point(out, ctx_ids::FRAMES, 0, frames as f64);
        add_output_point(out, ctx_ids::MODE, 0, f64::from(data.processMode));
        add_output_point(
            out,
            ctx_ids::STARTS,
            0,
            f64::from(self.starts.load(Ordering::Relaxed)),
        );
        if data.processContext.is_null() {
            return;
        }
        // SAFETY: valid context for the duration of the call.
        let c = unsafe { *data.processContext };
        for (id, value) in [
            (ctx_ids::TEMPO, c.tempo),
            (ctx_ids::PPQ, c.projectTimeMusic),
            (ctx_ids::BAR, c.barPositionMusic),
            (ctx_ids::CYCLE_START, c.cycleStartMusic),
            (ctx_ids::CYCLE_END, c.cycleEndMusic),
            (ctx_ids::STATE, f64::from(c.state)),
            (ctx_ids::SIG_NUM, f64::from(c.timeSigNumerator)),
            (ctx_ids::SIG_DEN, f64::from(c.timeSigDenominator)),
            (ctx_ids::SAMPLES, c.projectTimeSamples as f64),
            (ctx_ids::CONTINUOUS, c.continousTimeSamples as f64),
        ] {
            add_output_point(out, id, 0, value);
        }
    }

    fn process_sidechain(&self, data: &ProcessData) {
        let (ins, outs) = buses(data);
        let (Some(main), Some(output)) = (ins.first(), outs.first()) else {
            return;
        };
        let frames = data.numSamples.max(0) as usize;
        // Host contract kept by the legacy host and the SDK's own: every bus, an inactive one
        // too, comes with its channel count and channel array, and an inactive input with its
        // silence flags set. Some plugins read inactive buses; a host
        // that breaks this gets a constant -1 out of this fixture instead of a crash.
        let inactive_side_ok = ins.get(1).is_none_or(|b| {
            b.numChannels > 0 && (0..b.numChannels as usize).all(|c| !channel(b, c).is_null())
        });
        if !inactive_side_ok {
            for c in 0..output.numChannels.max(0) as usize {
                let out = channel(output, c);
                for i in 0..frames {
                    // SAFETY: `i < numSamples` within the host's channels.
                    unsafe { *out.add(i) = -1.0 };
                }
            }
            return;
        }
        // An inactive (silenced) sidechain is not mixed.
        let side = ins
            .get(1)
            .filter(|b| b.numChannels > 0 && b.silenceFlags == 0);
        for c in 0..output.numChannels.max(0) as usize {
            let out = channel(output, c);
            if out.is_null() {
                continue;
            }
            let inp = channel(main, c);
            let sc = side.map_or(core::ptr::null_mut(), |s| {
                channel(s, c.min(s.numChannels as usize - 1))
            });
            for i in 0..frames {
                // SAFETY: `i < numSamples` within the host's channels.
                unsafe {
                    let x = if inp.is_null() { 0.0 } else { *inp.add(i) };
                    let s = if sc.is_null() { 0.0 } else { *sc.add(i) };
                    *out.add(i) = x + s;
                }
            }
        }
    }

    // --- IEditController ------------------------------------------------------------------------

    /// `IEditController::setComponentState`.
    pub fn set_controller_component_state(&self, stream: *mut IBStream) -> tresult {
        // As single-component plug-ins of common frameworks answer: the controller half has
        // nothing to take from the component state. A host must not read it as a refusal.
        if self.kind == Kind::Sidechain {
            return vst3::Steinberg::kNotImplemented;
        }
        let bytes = read_all(stream);
        if self.apply_component_state(&bytes, true) {
            kResultOk
        } else {
            kResultFalse
        }
    }

    /// `IEditController::setState`.
    pub fn set_controller_state(&self, stream: *mut IBStream) -> tresult {
        *lock(&self.ui_state) = read_all(stream);
        kResultOk
    }

    /// `IEditController::getState`.
    pub fn get_controller_state(&self, stream: *mut IBStream) -> tresult {
        let bytes = lock(&self.ui_state).clone();
        write_all(stream, &bytes)
    }

    /// `IEditController::getParameterCount`.
    pub fn parameter_count(&self) -> int32 {
        fault_at("parameter-count");
        if self.odd == "counts" {
            return int32::MAX;
        }
        self.params.len() as int32
    }

    /// `IEditController::getParameterInfo`.
    pub fn parameter_info(&self, index: int32, info: *mut ParameterInfo) -> tresult {
        let Some(spec) = self.params.get(index.max(0) as usize) else {
            return kInvalidArgument;
        };
        if info.is_null() || index < 0 {
            return kInvalidArgument;
        }
        // SAFETY: valid out-pointer.
        let info = unsafe { &mut *info };
        info.id = spec.id;
        let renamed =
            self.kind == Kind::Inspector && spec.id == 0 && self.renamed.load(Ordering::Relaxed);
        let name = if renamed { "Level B" } else { spec.name };
        copy_wstring(name, &mut info.title);
        copy_wstring(name, &mut info.shortTitle);
        copy_wstring("", &mut info.units);
        info.stepCount = spec.steps;
        info.defaultNormalizedValue = if self.odd == "values" {
            f64::NAN
        } else {
            spec.default
        };
        info.unitId = 0;
        info.flags = spec.flags;
        kResultOk
    }

    /// `IEditController::getParamStringByValue`.
    pub fn param_string(&self, id: ParamID, value: f64, string: *mut String128) -> tresult {
        if string.is_null() || self.value(id).is_none() {
            return kInvalidArgument;
        }
        let text = match (self.kind, id) {
            (Kind::Gain, 1) | (Kind::Latency, 1) => {
                (if value >= 0.5 { "On" } else { "Off" }).to_owned()
            }
            (Kind::Gain, 0) => format!("{value:.2} x"),
            (Kind::Latency, 0) => format!("{} smp", (value * f64::from(MAX_LATENCY)).round()),
            _ => format!("{value:.3}"),
        };
        // SAFETY: valid out-pointer to 128 characters.
        copy_wstring(&text, unsafe { &mut *string });
        kResultOk
    }

    /// `IEditController::getParamValueByString`: the reverse of [`Self::param_string`]. The
    /// latency parameter reads "N smp" (or a bare number of samples), which is not its
    /// normalized value: a host must not take the typed number as one.
    pub fn param_from_string(&self, id: ParamID, string: *const TChar, value: *mut f64) -> tresult {
        if string.is_null() || value.is_null() || self.value(id).is_none() {
            return kInvalidArgument;
        }
        let mut units = Vec::new();
        for i in 0..128 {
            // SAFETY: the host passes a NUL-terminated string of at most 128 characters.
            let unit = unsafe { *string.add(i) };
            if unit == 0 {
                break;
            }
            units.push(u16::from_ne_bytes(unit.to_ne_bytes()));
        }
        let text = String::from_utf16_lossy(&units);
        let text = text.trim();
        let number = |suffix: &str| {
            text.strip_suffix(suffix)
                .unwrap_or(text)
                .trim()
                .parse::<f64>()
                .ok()
        };
        let parsed = match (self.kind, id) {
            (Kind::Gain, 1) | (Kind::Latency, 1) => match text {
                "On" => Some(1.0),
                "Off" => Some(0.0),
                _ => None,
            },
            (Kind::Gain, 0) => number("x"),
            (Kind::Latency, 0) => number("smp").map(|n| n / f64::from(MAX_LATENCY)),
            _ => number(""),
        };
        match parsed {
            Some(v) if v.is_finite() => {
                // SAFETY: checked non-null above.
                unsafe { *value = v.clamp(0.0, 1.0) };
                kResultOk
            }
            _ => kResultFalse,
        }
    }

    /// `IEditController::getParamNormalized`.
    pub fn param_normalized(&self, id: ParamID) -> f64 {
        if self.odd == "values" {
            return if id == 0 { f64::NAN } else { 7.0 };
        }
        self.value(id).map_or(0.0, load_f64)
    }

    /// `IEditController::setParamNormalized`.
    pub fn set_param_normalized(&self, id: ParamID, value: f64) -> tresult {
        let Some(v) = self.value(id) else {
            return kInvalidArgument;
        };
        store_f64(v, value);
        if self.kind == Kind::Latency && id == 0 {
            let samples = (value.clamp(0.0, 1.0) * f64::from(MAX_LATENCY)).round() as i64;
            self.send(c"setLatency", c"samples", samples);
            self.restart(RestartFlags_::kLatencyChanged);
        }
        if self.kind == Kind::Inspector && id == PROGRAM_PARAM {
            // A program sets the other parameters (here: Level) and tells the host.
            let index = (value.clamp(0.0, 1.0) * (PROGRAMS.len() - 1) as f64).round() as usize;
            if let Some(level) = self.value(0) {
                store_f64(level, PROGRAMS[index].1);
            }
            self.restart(RestartFlags_::kParamValuesChanged);
        }
        if self.kind == Kind::Inspector && id == TOUCH_PARAM {
            if let Some(level) = self.value(0) {
                store_f64(level, value);
            }
            if let Some(handler) = lock(&self.handler).clone() {
                // SAFETY: the host's handler is valid while installed.
                unsafe {
                    handler.beginEdit(0);
                    if self.odd == "values" {
                        handler.performEdit(0, f64::NAN);
                    }
                    handler.performEdit(0, value);
                    handler.endEdit(0);
                }
            }
        }
        if self.kind == Kind::Inspector && id == RENAME_PARAM && value >= 0.5 {
            self.renamed.store(true, Ordering::Relaxed);
            self.restart(RestartFlags_::kParamTitlesChanged);
        }
        kResultOk
    }

    /// `IUnitInfo::getUnitCount`: one root unit.
    pub fn unit_count(&self) -> int32 {
        1
    }

    /// `IUnitInfo::getUnitInfo`: the root unit; only the inspector has a program list.
    pub fn unit_info(&self, index: int32, info: *mut UnitInfo) -> tresult {
        if index != 0 || info.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: valid out-pointer.
        let info = unsafe { &mut *info };
        info.id = kRootUnitId;
        info.parentUnitId = -1;
        copy_wstring("Root", &mut info.name);
        info.programListId = if self.kind == Kind::Inspector {
            PROGRAM_LIST
        } else {
            kNoProgramListId
        };
        kResultOk
    }

    /// `IUnitInfo::getProgramListCount`.
    pub fn program_list_count(&self) -> int32 {
        int32::from(self.kind == Kind::Inspector)
    }

    /// `IUnitInfo::getProgramListInfo`.
    pub fn program_list_info(&self, index: int32, info: *mut ProgramListInfo) -> tresult {
        if index != 0 || self.kind != Kind::Inspector || info.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: valid out-pointer.
        let info = unsafe { &mut *info };
        info.id = PROGRAM_LIST;
        copy_wstring("Factory", &mut info.name);
        info.programCount = if self.odd == "counts" {
            200_000
        } else {
            PROGRAMS.len() as int32
        };
        kResultOk
    }

    /// `IUnitInfo::getProgramName`.
    pub fn program_name(&self, list: ProgramListID, index: int32, name: *mut String128) -> tresult {
        let program = usize::try_from(index).ok().and_then(|i| PROGRAMS.get(i));
        match program {
            Some((text, _)) if list == PROGRAM_LIST && !name.is_null() => {
                // SAFETY: valid out-pointer to 128 characters.
                copy_wstring(text, unsafe { &mut *name });
                kResultOk
            }
            _ => kInvalidArgument,
        }
    }

    /// `IEditController::setComponentHandler`.
    pub fn set_handler(&self, handler: *mut IComponentHandler) -> tresult {
        fault_at("set-handler");
        // SAFETY: the host passes its handler or null.
        *lock(&self.handler) = unsafe { ComRef::from_raw(handler) }.map(|h| h.to_com_ptr());
        kResultOk
    }

    /// `IMidiMapping::getMidiControllerAssignment` (inspector: CC1 -> Mod, pitch bend -> Bend).
    pub fn midi_assignment(&self, bus: int32, number: i16, id: *mut ParamID) -> tresult {
        fault_at("midi-map");
        if self.kind != Kind::Inspector || bus != 0 || id.is_null() {
            return kResultFalse;
        }
        let target = match number {
            1 => 5,
            n if i32::from(n) == vst3::Steinberg::Vst::ControllerNumbers_::kPitchBend as i32 => 6,
            _ => return kResultFalse,
        };
        // SAFETY: valid out-pointer.
        unsafe { *id = target };
        kResultTrue
    }

    /// `INoteExpressionController::getNoteExpressionCount` (inspector: tuning only).
    pub fn note_expression_count(&self, bus: int32) -> int32 {
        int32::from(self.kind == Kind::Inspector && bus == 0)
    }

    /// `INoteExpressionController::getNoteExpressionInfo` (inspector: `kTuningTypeID`, +/-120
    /// semitones around 0.5).
    pub fn note_expression_info(
        &self,
        bus: int32,
        index: int32,
        info: *mut vst3::Steinberg::Vst::NoteExpressionTypeInfo,
    ) -> tresult {
        if self.note_expression_count(bus) == 0 || index != 0 || info.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: valid out-pointer.
        let info = unsafe { &mut *info };
        info.typeId = vst3::Steinberg::Vst::NoteExpressionTypeIDs_::kTuningTypeID;
        copy_wstring("Tuning", &mut info.title);
        copy_wstring("Tun", &mut info.shortTitle);
        copy_wstring("st", &mut info.units);
        info.unitId = -1;
        info.valueDesc.defaultValue = 0.5;
        info.valueDesc.minimum = 0.0;
        info.valueDesc.maximum = 1.0;
        info.valueDesc.stepCount = 0;
        info.associatedParameterId = vst3::Steinberg::Vst::kNoParamId;
        info.flags =
            vst3::Steinberg::Vst::NoteExpressionTypeInfo_::NoteExpressionTypeFlags_::kIsBipolar
                as int32;
        kResultOk
    }
}

/// Raises an access violation (the deliberate crash of the crash fixture).
#[cfg(target_os = "windows")]
pub fn crash() {
    unsafe extern "system" {
        fn RaiseException(code: u32, flags: u32, count: u32, arguments: *const usize);
    }
    const EXCEPTION_ACCESS_VIOLATION: u32 = 0xC000_0005;
    // SAFETY: raising a structured exception is the purpose of this fixture; a host without a
    // crash shield terminates here.
    unsafe { RaiseException(EXCEPTION_ACCESS_VIOLATION, 0, 0, core::ptr::null()) };
}

/// Raises `SIGSEGV` (the deliberate crash of the crash fixture); a host without a crash shield
/// terminates here.
#[cfg(unix)]
pub fn crash() {
    unsafe extern "C" {
        fn raise(signal: i32) -> i32;
    }
    const SIGSEGV: i32 = 11;
    // SAFETY: raising the fault signal is the purpose of this fixture.
    unsafe { raise(SIGSEGV) };
}

/// Aborts the process (the deliberate crash of the crash fixture).
#[cfg(not(any(windows, unix)))]
pub fn crash() {
    std::process::abort();
}

// ---------------------------------------------------------------------------------------------
// COM classes
// ---------------------------------------------------------------------------------------------

/// Implements `IPluginBase`, `IComponent` and `IAudioProcessor` by delegating to `self.0`.
macro_rules! impl_component {
    ($ty:ty) => {
        impl vst3::Steinberg::IPluginBaseTrait for $ty {
            unsafe fn initialize(
                &self,
                context: *mut vst3::Steinberg::FUnknown,
            ) -> vst3::Steinberg::tresult {
                self.0.initialize(context)
            }
            unsafe fn terminate(&self) -> vst3::Steinberg::tresult {
                self.0.terminate()
            }
        }

        impl vst3::Steinberg::Vst::IComponentTrait for $ty {
            unsafe fn getControllerClassId(
                &self,
                class_id: *mut vst3::Steinberg::TUID,
            ) -> vst3::Steinberg::tresult {
                self.0.controller_class_id(class_id)
            }
            unsafe fn setIoMode(
                &self,
                _mode: vst3::Steinberg::Vst::IoMode,
            ) -> vst3::Steinberg::tresult {
                vst3::Steinberg::kResultOk
            }
            unsafe fn getBusCount(
                &self,
                media: vst3::Steinberg::Vst::MediaType,
                dir: vst3::Steinberg::Vst::BusDirection,
            ) -> vst3::Steinberg::int32 {
                self.0.bus_count(media, dir)
            }
            unsafe fn getBusInfo(
                &self,
                media: vst3::Steinberg::Vst::MediaType,
                dir: vst3::Steinberg::Vst::BusDirection,
                index: vst3::Steinberg::int32,
                bus: *mut vst3::Steinberg::Vst::BusInfo,
            ) -> vst3::Steinberg::tresult {
                self.0.bus_info(media, dir, index, bus)
            }
            unsafe fn getRoutingInfo(
                &self,
                _in_info: *mut vst3::Steinberg::Vst::RoutingInfo,
                _out_info: *mut vst3::Steinberg::Vst::RoutingInfo,
            ) -> vst3::Steinberg::tresult {
                vst3::Steinberg::kNotImplemented
            }
            unsafe fn activateBus(
                &self,
                media: vst3::Steinberg::Vst::MediaType,
                dir: vst3::Steinberg::Vst::BusDirection,
                index: vst3::Steinberg::int32,
                state: vst3::Steinberg::TBool,
            ) -> vst3::Steinberg::tresult {
                self.0.activate_bus(media, dir, index, state)
            }
            unsafe fn setActive(&self, state: vst3::Steinberg::TBool) -> vst3::Steinberg::tresult {
                if state != 0 {
                    sleep_from_env("HYPERION_TEST_VST3_ACTIVATE_SLEEP_MS");
                }
                vst3::Steinberg::kResultOk
            }
            unsafe fn setState(
                &self,
                state: *mut vst3::Steinberg::IBStream,
            ) -> vst3::Steinberg::tresult {
                self.0.set_component_state(state)
            }
            unsafe fn getState(
                &self,
                state: *mut vst3::Steinberg::IBStream,
            ) -> vst3::Steinberg::tresult {
                self.0.get_component_state(state)
            }
        }

        impl vst3::Steinberg::Vst::IAudioProcessorTrait for $ty {
            unsafe fn setBusArrangements(
                &self,
                inputs: *mut vst3::Steinberg::Vst::SpeakerArrangement,
                num_ins: vst3::Steinberg::int32,
                outputs: *mut vst3::Steinberg::Vst::SpeakerArrangement,
                num_outs: vst3::Steinberg::int32,
            ) -> vst3::Steinberg::tresult {
                self.0.set_arrangements(inputs, num_ins, outputs, num_outs)
            }
            unsafe fn getBusArrangement(
                &self,
                dir: vst3::Steinberg::Vst::BusDirection,
                index: vst3::Steinberg::int32,
                arr: *mut vst3::Steinberg::Vst::SpeakerArrangement,
            ) -> vst3::Steinberg::tresult {
                self.0.arrangement(dir, index, arr)
            }
            unsafe fn canProcessSampleSize(
                &self,
                size: vst3::Steinberg::int32,
            ) -> vst3::Steinberg::tresult {
                if size
                    == vst3::Steinberg::Vst::SymbolicSampleSizes_::kSample32
                        as vst3::Steinberg::int32
                {
                    vst3::Steinberg::kResultTrue
                } else {
                    vst3::Steinberg::kResultFalse
                }
            }
            unsafe fn getLatencySamples(&self) -> vst3::Steinberg::uint32 {
                self.0.latency_samples()
            }
            unsafe fn setupProcessing(
                &self,
                setup: *mut vst3::Steinberg::Vst::ProcessSetup,
            ) -> vst3::Steinberg::tresult {
                self.0.setup(setup)
            }
            unsafe fn setProcessing(
                &self,
                state: vst3::Steinberg::TBool,
            ) -> vst3::Steinberg::tresult {
                self.0.set_processing(state)
            }
            unsafe fn process(
                &self,
                data: *mut vst3::Steinberg::Vst::ProcessData,
            ) -> vst3::Steinberg::tresult {
                self.0.process(data)
            }
            unsafe fn getTailSamples(&self) -> vst3::Steinberg::uint32 {
                self.0.tail_samples()
            }
        }
    };
}

/// Implements `IEditController` by delegating to `self.0`.
macro_rules! impl_controller {
    ($ty:ty) => {
        impl vst3::Steinberg::Vst::IEditControllerTrait for $ty {
            unsafe fn setComponentState(
                &self,
                state: *mut vst3::Steinberg::IBStream,
            ) -> vst3::Steinberg::tresult {
                self.0.set_controller_component_state(state)
            }
            unsafe fn setState(
                &self,
                state: *mut vst3::Steinberg::IBStream,
            ) -> vst3::Steinberg::tresult {
                self.0.set_controller_state(state)
            }
            unsafe fn getState(
                &self,
                state: *mut vst3::Steinberg::IBStream,
            ) -> vst3::Steinberg::tresult {
                self.0.get_controller_state(state)
            }
            unsafe fn getParameterCount(&self) -> vst3::Steinberg::int32 {
                self.0.parameter_count()
            }
            unsafe fn getParameterInfo(
                &self,
                index: vst3::Steinberg::int32,
                info: *mut vst3::Steinberg::Vst::ParameterInfo,
            ) -> vst3::Steinberg::tresult {
                self.0.parameter_info(index, info)
            }
            unsafe fn getParamStringByValue(
                &self,
                id: vst3::Steinberg::Vst::ParamID,
                value: vst3::Steinberg::Vst::ParamValue,
                string: *mut vst3::Steinberg::Vst::String128,
            ) -> vst3::Steinberg::tresult {
                self.0.param_string(id, value, string)
            }
            unsafe fn getParamValueByString(
                &self,
                id: vst3::Steinberg::Vst::ParamID,
                string: *mut vst3::Steinberg::Vst::TChar,
                value: *mut vst3::Steinberg::Vst::ParamValue,
            ) -> vst3::Steinberg::tresult {
                self.0.param_from_string(id, string, value)
            }
            unsafe fn normalizedParamToPlain(
                &self,
                _id: vst3::Steinberg::Vst::ParamID,
                value: vst3::Steinberg::Vst::ParamValue,
            ) -> vst3::Steinberg::Vst::ParamValue {
                value
            }
            unsafe fn plainParamToNormalized(
                &self,
                _id: vst3::Steinberg::Vst::ParamID,
                value: vst3::Steinberg::Vst::ParamValue,
            ) -> vst3::Steinberg::Vst::ParamValue {
                value
            }
            unsafe fn getParamNormalized(
                &self,
                id: vst3::Steinberg::Vst::ParamID,
            ) -> vst3::Steinberg::Vst::ParamValue {
                self.0.param_normalized(id)
            }
            unsafe fn setParamNormalized(
                &self,
                id: vst3::Steinberg::Vst::ParamID,
                value: vst3::Steinberg::Vst::ParamValue,
            ) -> vst3::Steinberg::tresult {
                self.0.set_param_normalized(id, value)
            }
            unsafe fn setComponentHandler(
                &self,
                handler: *mut vst3::Steinberg::Vst::IComponentHandler,
            ) -> vst3::Steinberg::tresult {
                self.0.set_handler(handler)
            }
            unsafe fn createView(
                &self,
                name: vst3::Steinberg::FIDString,
            ) -> *mut vst3::Steinberg::IPlugView {
                self.0.create_view(name)
            }
        }
    };
}

/// Implements `IConnectionPoint` by delegating to `self.0`.
macro_rules! impl_connection {
    ($ty:ty) => {
        impl vst3::Steinberg::Vst::IConnectionPointTrait for $ty {
            unsafe fn connect(
                &self,
                other: *mut vst3::Steinberg::Vst::IConnectionPoint,
            ) -> vst3::Steinberg::tresult {
                self.0.connect(other)
            }
            unsafe fn disconnect(
                &self,
                _other: *mut vst3::Steinberg::Vst::IConnectionPoint,
            ) -> vst3::Steinberg::tresult {
                self.0.disconnect()
            }
            unsafe fn notify(
                &self,
                message: *mut vst3::Steinberg::Vst::IMessage,
            ) -> vst3::Steinberg::tresult {
                self.0.notify(message)
            }
        }
    };
}

/// Single object with component, processor and controller (gain, inspector).
pub struct SingleComponent(pub Core);

impl vst3::Class for SingleComponent {
    type Interfaces = (
        vst3::Steinberg::Vst::IComponent,
        vst3::Steinberg::Vst::IAudioProcessor,
        vst3::Steinberg::Vst::IEditController,
        vst3::Steinberg::Vst::IMidiMapping,
        vst3::Steinberg::Vst::INoteExpressionController,
        vst3::Steinberg::Vst::IUnitInfo,
    );
}
impl_component!(SingleComponent);
impl_controller!(SingleComponent);

impl vst3::Steinberg::Vst::IUnitInfoTrait for SingleComponent {
    unsafe fn getUnitCount(&self) -> int32 {
        self.0.unit_count()
    }
    unsafe fn getUnitInfo(&self, index: int32, info: *mut UnitInfo) -> tresult {
        self.0.unit_info(index, info)
    }
    unsafe fn getProgramListCount(&self) -> int32 {
        self.0.program_list_count()
    }
    unsafe fn getProgramListInfo(&self, index: int32, info: *mut ProgramListInfo) -> tresult {
        self.0.program_list_info(index, info)
    }
    unsafe fn getProgramName(
        &self,
        list: ProgramListID,
        index: int32,
        name: *mut String128,
    ) -> tresult {
        self.0.program_name(list, index, name)
    }
    unsafe fn getProgramInfo(
        &self,
        _list: ProgramListID,
        _index: int32,
        _attribute: vst3::Steinberg::Vst::CString,
        _value: *mut String128,
    ) -> tresult {
        kResultFalse
    }
    unsafe fn hasProgramPitchNames(&self, _list: ProgramListID, _index: int32) -> tresult {
        kResultFalse
    }
    unsafe fn getProgramPitchName(
        &self,
        _list: ProgramListID,
        _index: int32,
        _pitch: int16,
        _name: *mut String128,
    ) -> tresult {
        kResultFalse
    }
    unsafe fn getSelectedUnit(&self) -> UnitID {
        kRootUnitId
    }
    unsafe fn selectUnit(&self, _unit: UnitID) -> tresult {
        kResultOk
    }
    unsafe fn getUnitByBus(
        &self,
        _kind: vst3::Steinberg::Vst::MediaType,
        _dir: vst3::Steinberg::Vst::BusDirection,
        _bus: int32,
        _channel: int32,
        unit: *mut UnitID,
    ) -> tresult {
        if unit.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: valid out-pointer.
        unsafe { *unit = kRootUnitId };
        kResultOk
    }
    unsafe fn setUnitProgramData(
        &self,
        _list: int32,
        _index: int32,
        _data: *mut IBStream,
    ) -> tresult {
        kResultFalse
    }
}

impl vst3::Steinberg::Vst::IMidiMappingTrait for SingleComponent {
    unsafe fn getMidiControllerAssignment(
        &self,
        bus: int32,
        _channel: i16,
        number: vst3::Steinberg::Vst::CtrlNumber,
        id: *mut ParamID,
    ) -> tresult {
        self.0.midi_assignment(bus, number, id)
    }
}

impl vst3::Steinberg::Vst::INoteExpressionControllerTrait for SingleComponent {
    unsafe fn getNoteExpressionCount(&self, bus: int32, _channel: int16) -> int32 {
        self.0.note_expression_count(bus)
    }
    unsafe fn getNoteExpressionInfo(
        &self,
        bus: int32,
        _channel: int16,
        index: int32,
        info: *mut vst3::Steinberg::Vst::NoteExpressionTypeInfo,
    ) -> tresult {
        self.0.note_expression_info(bus, index, info)
    }
    unsafe fn getNoteExpressionStringByValue(
        &self,
        _bus: int32,
        _channel: int16,
        _id: vst3::Steinberg::Vst::NoteExpressionTypeID,
        _value: vst3::Steinberg::Vst::NoteExpressionValue,
        _string: *mut String128,
    ) -> tresult {
        kResultFalse
    }
    unsafe fn getNoteExpressionValueByString(
        &self,
        _bus: int32,
        _channel: int16,
        _id: vst3::Steinberg::Vst::NoteExpressionTypeID,
        _string: *const TChar,
        _value: *mut vst3::Steinberg::Vst::NoteExpressionValue,
    ) -> tresult {
        kResultFalse
    }
}

/// Component without a controller (sidechain, crash).
pub struct BareComponent(pub Core);

impl vst3::Class for BareComponent {
    type Interfaces = (
        vst3::Steinberg::Vst::IComponent,
        vst3::Steinberg::Vst::IAudioProcessor,
    );
}
impl_component!(BareComponent);

/// Component half of the latency fixture.
pub struct SplitComponent(pub Core);

impl vst3::Class for SplitComponent {
    type Interfaces = (
        vst3::Steinberg::Vst::IComponent,
        vst3::Steinberg::Vst::IAudioProcessor,
        vst3::Steinberg::Vst::IConnectionPoint,
    );
}
impl_component!(SplitComponent);
impl_connection!(SplitComponent);

/// Controller half of the latency fixture.
pub struct SplitController(pub Core);

impl vst3::Class for SplitController {
    type Interfaces = (
        vst3::Steinberg::Vst::IEditController,
        vst3::Steinberg::Vst::IConnectionPoint,
    );
}

impl vst3::Steinberg::IPluginBaseTrait for SplitController {
    unsafe fn initialize(&self, context: *mut FUnknown) -> tresult {
        self.0.initialize(context)
    }
    unsafe fn terminate(&self) -> tresult {
        self.0.terminate()
    }
}
impl_controller!(SplitController);
impl_connection!(SplitController);

/// Creates the object for `cid` and queries `iid` into `obj` (`IPluginFactory::createInstance`).
///
/// # Safety
/// `cid` and `iid` must point to 16-byte ids and `obj` must be a valid out-pointer.
pub unsafe fn create_instance(
    cid: *const c_char,
    iid: *const c_char,
    obj: *mut *mut c_void,
    allowed: &[TUID],
) -> tresult {
    if cid.is_null() || iid.is_null() || obj.is_null() {
        return kInvalidArgument;
    }
    // SAFETY: caller guarantees 16 readable bytes.
    let cid: TUID = unsafe { *cid.cast::<TUID>() };
    if !allowed.contains(&cid) {
        return kInvalidArgument;
    }
    let unknown: Option<ComPtr<FUnknown>> = match cid {
        GAIN_CID => {
            vst3::ComWrapper::new(SingleComponent(Core::new(Kind::Gain, false))).to_com_ptr()
        }
        SPLIT_GAIN_CID => vst3::ComWrapper::new(SingleComponent(
            Core::new(Kind::Gain, false).with_split_state(),
        ))
        .to_com_ptr(),
        INSPECTOR_CID => {
            vst3::ComWrapper::new(SingleComponent(Core::new(Kind::Inspector, false))).to_com_ptr()
        }
        LATENCY_CID => {
            vst3::ComWrapper::new(SplitComponent(Core::new(Kind::Latency, false))).to_com_ptr()
        }
        LATENCY_CONTROLLER_CID => {
            vst3::ComWrapper::new(SplitController(Core::new(Kind::Latency, true))).to_com_ptr()
        }
        SIDECHAIN_CID => {
            vst3::ComWrapper::new(BareComponent(Core::new(Kind::Sidechain, false))).to_com_ptr()
        }
        CRASH_CID => {
            vst3::ComWrapper::new(BareComponent(Core::new(Kind::Crash, false))).to_com_ptr()
        }
        MULTI_OUT_CID => {
            vst3::ComWrapper::new(BareComponent(Core::new(Kind::MultiOut, false))).to_com_ptr()
        }
        _ => None,
    };
    let Some(unknown) = unknown else {
        return kInvalidArgument;
    };
    let ptr = unknown.as_ptr();
    // SAFETY: `ptr` is a live object; `queryInterface` adds the reference it returns.
    unsafe { ((*(*ptr).vtbl).queryInterface)(ptr, iid.cast::<TUID>(), obj) }
}
