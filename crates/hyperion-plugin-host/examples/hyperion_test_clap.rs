//! CLAP test plugins for the plugin-host integration tests (`tests/clap_host.rs`): one module whose
//! factory exports every fixture plugin. Written against the raw CLAP C ABI (`clap-sys`) so that
//! protocol corner cases and faults can be produced on purpose. Built as a `cdylib` by
//! `cargo test -p hyperion-plugin-host`; never shipped.
//!
//! | Plugin | Ports | What it checks |
//! | --- | --- | --- |
//! | Gain | stereo effect | sample-accurate automation, bypass, state extension, latency and restart, tail, GUI, timers, posix fd (Linux), `CLAP_PROCESS_ERROR`, presets |
//! | Inspector | notes in/out (CLAP preferred), stereo out | note events, transport, render mode, output parameters and gestures, parameter cookies, state fallback |
//! | Inspector MIDI | notes in/out (MIDI only), stereo out | MIDI dialect conversion |
//! | Crash | stereo effect | crash containment (raises an access violation in `process`) |
//! | Multi Out | instrument: main stereo, `Aux 1` stereo and `Aux 2` mono out | multi-output routing |
//! | Sidechain | stereo effect with a stereo `Sidechain` input port | sidechain routing: main + [`SIDECHAIN_KEY_GAIN`] x key |
//!
//! `HYPERION_TEST_CLAP_SLOW_STATE_MS` makes every state load sleep that many milliseconds first
//! (a heavy instrument loading a large patch).
//!
//! `HYPERION_TEST_CLAP_CRASH` changes how the Crash plugin fails in `process` (sandbox tests):
//! `abort` ends the process (no structured exception to catch), `hang` never returns, `stall`
//! does not fail: it plays its input at [`STALL_GAIN`] but sleeps [`STALL_MS`] in its
//! [`STALL_CALL`]th `process` call (forced sandbox misses and recovery). `stall_on_cue` plays the
//! same and sleeps in every call whose first input sample is [`STALL_CUE`] or more, so the test
//! picks the moment. `HYPERION_TEST_CLAP_STALL_MS` is the length of these sleeps instead of
//! [`STALL_MS`] (a sampler that reads its library in its audio call). `hang_main` does not
//! fail in `process` (it plays its input unchanged) but sleeps [`HANG_MAIN_SECS`] in `activate`,
//! a main-thread call the host puts on the crash marker (the application's hang watchdog).
//!
//! The module also exports a preset-discovery factory: presets inside the module
//! (`FACTORY_PRESETS`, one of them for Inspector) and `*.hclpreset` files (text
//! `gain <value>`) in the directory `hyperion_test_clap_presets` next to the module. Gain loads
//! both kinds through `clap_plugin_preset_load`.
//!
//! The ids and values the tests rely on are listed as constants at the top.
#![allow(
    clippy::cast_possible_truncation,
    clippy::float_cmp,
    reason = "test fixture: CLAP sizes are small and sentinel values are exact"
)]

#[path = "common/ara_fixture.rs"]
mod ara;

use std::cell::UnsafeCell;
use std::ffi::CString;
use std::ffi::{CStr, c_char, c_void};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

use clap_sys::audio_buffer::clap_audio_buffer;
use clap_sys::entry::clap_plugin_entry;
use clap_sys::events::{
    CLAP_CORE_EVENT_SPACE_ID, CLAP_EVENT_MIDI, CLAP_EVENT_MIDI2, CLAP_EVENT_NOTE_CHOKE,
    CLAP_EVENT_NOTE_EXPRESSION, CLAP_EVENT_NOTE_OFF, CLAP_EVENT_NOTE_ON,
    CLAP_EVENT_PARAM_GESTURE_BEGIN, CLAP_EVENT_PARAM_GESTURE_END, CLAP_EVENT_PARAM_VALUE,
    clap_event_header, clap_event_midi, clap_event_note, clap_event_param_gesture,
    clap_event_param_value, clap_input_events, clap_output_events,
};
use clap_sys::ext::audio_ports::{
    CLAP_AUDIO_PORT_IS_MAIN, CLAP_EXT_AUDIO_PORTS, CLAP_PORT_MONO, CLAP_PORT_STEREO,
    clap_audio_port_info, clap_plugin_audio_ports,
};
use clap_sys::ext::gui::{
    CLAP_EXT_GUI, CLAP_WINDOW_API_COCOA, CLAP_WINDOW_API_WIN32, CLAP_WINDOW_API_X11,
    clap_gui_resize_hints, clap_host_gui, clap_plugin_gui, clap_window,
};
use clap_sys::ext::latency::{CLAP_EXT_LATENCY, clap_host_latency, clap_plugin_latency};
use clap_sys::ext::note_ports::{
    CLAP_EXT_NOTE_PORTS, CLAP_NOTE_DIALECT_CLAP, CLAP_NOTE_DIALECT_MIDI,
    CLAP_NOTE_DIALECT_MIDI_MPE, clap_note_port_info, clap_plugin_note_ports,
};
use clap_sys::ext::params::{
    CLAP_EXT_PARAMS, CLAP_PARAM_IS_AUTOMATABLE, CLAP_PARAM_IS_BYPASS, CLAP_PARAM_IS_ENUM,
    CLAP_PARAM_IS_READONLY, CLAP_PARAM_IS_STEPPED, CLAP_PARAM_RESCAN_INFO,
    CLAP_PARAM_RESCAN_VALUES, clap_host_params, clap_param_info, clap_plugin_params,
};
use clap_sys::ext::preset_load::{
    CLAP_EXT_PRESET_LOAD, clap_host_preset_load, clap_plugin_preset_load,
};
use clap_sys::ext::render::{
    CLAP_EXT_RENDER, CLAP_RENDER_OFFLINE, CLAP_RENDER_REALTIME, clap_plugin_render,
    clap_plugin_render_mode,
};
use clap_sys::ext::state::{CLAP_EXT_STATE, clap_host_state, clap_plugin_state};
use clap_sys::ext::tail::{CLAP_EXT_TAIL, clap_host_tail, clap_plugin_tail};
use clap_sys::ext::timer_support::{
    CLAP_EXT_TIMER_SUPPORT, clap_host_timer_support, clap_plugin_timer_support,
};
use clap_sys::factory::plugin_factory::{CLAP_PLUGIN_FACTORY_ID, clap_plugin_factory};
use clap_sys::factory::preset_discovery::{
    CLAP_PRESET_DISCOVERY_FACTORY_ID, CLAP_PRESET_DISCOVERY_IS_FACTORY_CONTENT,
    CLAP_PRESET_DISCOVERY_IS_USER_CONTENT, CLAP_PRESET_DISCOVERY_LOCATION_FILE,
    CLAP_PRESET_DISCOVERY_LOCATION_PLUGIN, clap_preset_discovery_factory,
    clap_preset_discovery_filetype, clap_preset_discovery_indexer, clap_preset_discovery_location,
    clap_preset_discovery_location_kind, clap_preset_discovery_metadata_receiver,
    clap_preset_discovery_provider, clap_preset_discovery_provider_descriptor,
};
use clap_sys::fixedpoint::{CLAP_BEATTIME_FACTOR, CLAP_SECTIME_FACTOR};
use clap_sys::host::clap_host;
use clap_sys::id::{CLAP_INVALID_ID, clap_id};
use clap_sys::plugin::{clap_plugin, clap_plugin_descriptor};
use clap_sys::process::{
    CLAP_PROCESS_CONTINUE, CLAP_PROCESS_ERROR, clap_process, clap_process_status,
};
use clap_sys::stream::{clap_istream, clap_ostream};
use clap_sys::universal_plugin_id::clap_universal_plugin_id;
use clap_sys::version::CLAP_VERSION;

// ---------------------------------------------------------------------------------------------
// Ids and values the tests rely on
// ---------------------------------------------------------------------------------------------

/// Gain: linear gain, `0..=1`.
const GAIN: u32 = 0;
/// Gain: bypass switch (the `CLAP_PARAM_IS_BYPASS` parameter).
const BYPASS: u32 = 1;
/// Gain: mode enum `0..=3`; mode 3 ("Broken") makes `process` return `CLAP_PROCESS_ERROR`.
const MODE: u32 = 2;
/// Gain: latency in frames, `0..=8192` (applied on the next activation, restart requested).
const LATENCY: u32 = 3;
/// Gain: read-only count of timer ticks.
const TICKS: u32 = 4;
/// Gain (Linux): read-only count of `on_fd` calls for the pipe Gain registers through
/// `clap.posix-fd-support` in `init`. One byte waits in the pipe, so the host's first poll
/// reports it; the plugin reads it, and the pipe stays quiet afterwards.
#[cfg(target_os = "linux")]
const FD_EVENTS: u32 = 5;
/// Gain parameters (one more on Linux: [`FD_EVENTS`]).
const GAIN_PARAM_COUNT: usize = if cfg!(target_os = "linux") { 6 } else { 5 };
/// Inspector: plain automatable value, `0..=1`.
const VALUE: u32 = 0;
/// Inspector: stepped value `0..=10`; each change also emits a gesture on [`VALUE`].
const STEPS: u32 = 1;
/// Inspector: set to 1 through `params.flush` (main thread, plugin inactive), "Value" is renamed
/// "Value B" and the host is told (`rescan(CLAP_PARAM_RESCAN_INFO)`).
const RENAME: u32 = 2;
/// Inspector: read-only echo of input parameter `n` is `ECHO + n`.
const ECHO: u32 = 10_000;
/// Inspector: first read-only process-context parameter (see `process_inspector`).
const CTX_BASE: u32 = 1000;
/// Upper bound of the context and tick parameters (a power of two keeps normalization exact).
const CTX_SCALE: f64 = 1_048_576.0;
/// Gain tail in frames at mode 0; mode `m` reports `GAIN_TAIL * (m + 1)` (see [`gain_tail`]).
const GAIN_TAIL: u32 = 1000;
/// Largest latency of the gain plugin.
const MAX_LATENCY: u32 = 8192;
/// Gain timer period.
const TIMER_PERIOD_MS: u32 = 10;
/// Presets inside the module: name, load key, plugin id, Gain value.
const FACTORY_PRESETS: [(&CStr, &CStr, &CStr, f64); 4] = [
    (c"Unity", c"0", c"com.hyperiondaw.test.gain", 1.0),
    (c"Half", c"1", c"com.hyperiondaw.test.gain", 0.5),
    (
        c"Inspector Only",
        c"2",
        c"com.hyperiondaw.test.inspector",
        0.0,
    ),
    (c"Quiet", c"3", c"com.hyperiondaw.test.gain", 0.25),
];
/// Milliseconds every state load sleeps first, when set (sandbox timeout tests).
const SLOW_STATE_ENV: &str = "HYPERION_TEST_CLAP_SLOW_STATE_MS";

/// What the plug-ins of this process report wrongly (`HYPERION_TEST_CLAP_ODD`): `counts` (the
/// parameter count), `values` (parameter values that are no numbers) or `huge-state` (the saved
/// state has [`HUGE_STATE`] bytes). Read once, before any processing.
fn odd(what: &str) -> bool {
    static ODD: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ODD.get_or_init(|| std::env::var("HYPERION_TEST_CLAP_ODD").unwrap_or_default()) == what
}

/// More than one control message of the sandbox can carry.
const HUGE_STATE: usize = (256 << 20) + 1;
/// Extension of the preset files.
const PRESET_EXTENSION: &CStr = c"hclpreset";
/// Directory of the preset files, next to the module.
const PRESET_DIR: &str = "hyperion_test_clap_presets";
const STATE_MAGIC: &[u8; 4] = b"HCLP";
const STATE_VERSION: u32 = 1;
const STATE_LEN: usize = 8 + 4 * 8;
/// Gain editor: initial and minimum size.
const GUI_SIZE: (u32, u32) = (400, 300);
const GUI_MIN: (u32, u32) = (200, 150);

// ---------------------------------------------------------------------------------------------
// Descriptors
// ---------------------------------------------------------------------------------------------

/// Null-terminated feature list (pointers to static strings).
struct Features<const N: usize>([*const c_char; N]);

// SAFETY: the pointers refer to immutable static C strings.
unsafe impl<const N: usize> Sync for Features<N> {}

static GAIN_FEATURES: Features<3> = Features([
    c"audio-effect".as_ptr(),
    c"stereo".as_ptr(),
    core::ptr::null(),
]);
static INSPECTOR_FEATURES: Features<4> = Features([
    c"instrument".as_ptr(),
    c"synthesizer".as_ptr(),
    c"stereo".as_ptr(),
    core::ptr::null(),
]);
static CRASH_FEATURES: Features<2> = Features([c"audio-effect".as_ptr(), core::ptr::null()]);
static MULTI_OUT_FEATURES: Features<2> = Features([c"instrument".as_ptr(), core::ptr::null()]);
static SIDECHAIN_FEATURES: Features<2> = Features([c"audio-effect".as_ptr(), core::ptr::null()]);

const fn descriptor(
    id: &'static CStr,
    name: &'static CStr,
    version: &'static CStr,
    description: &'static CStr,
    features: *const *const c_char,
) -> clap_plugin_descriptor {
    clap_plugin_descriptor {
        clap_version: CLAP_VERSION,
        id: id.as_ptr(),
        name: name.as_ptr(),
        vendor: c" HyperION Test ".as_ptr(),
        url: c"https://example.invalid/hyperion".as_ptr(),
        manual_url: c"".as_ptr(),
        support_url: c"".as_ptr(),
        version: version.as_ptr(),
        description: description.as_ptr(),
        features,
    }
}

static GAIN_DESC: clap_plugin_descriptor = descriptor(
    c"com.hyperiondaw.test.gain",
    c"HyperION Test CLAP Gain",
    c" 1.2.3 ",
    c"Gain stage for host tests",
    GAIN_FEATURES.0.as_ptr(),
);
static INSPECTOR_DESC: clap_plugin_descriptor = descriptor(
    c"com.hyperiondaw.test.inspector",
    c"  HyperION Test CLAP Inspector ",
    c"2.0",
    c"Event and context inspector",
    INSPECTOR_FEATURES.0.as_ptr(),
);
static INSPECTOR_MIDI_DESC: clap_plugin_descriptor = descriptor(
    c"com.hyperiondaw.test.inspector-midi",
    c"HyperION Test CLAP Inspector MIDI",
    c"2.0",
    c"Event inspector speaking MIDI only",
    INSPECTOR_FEATURES.0.as_ptr(),
);
static CRASH_DESC: clap_plugin_descriptor = descriptor(
    c"com.hyperiondaw.test.crash",
    c"HyperION Test CLAP Crash",
    c"0.1",
    c"",
    CRASH_FEATURES.0.as_ptr(),
);
static MULTI_OUT_DESC: clap_plugin_descriptor = descriptor(
    c"com.hyperiondaw.test.multi-out",
    c"HyperION Test CLAP Multi Out",
    c"1.0",
    c"Instrument with two auxiliary outputs",
    MULTI_OUT_FEATURES.0.as_ptr(),
);

static SIDECHAIN_DESC: clap_plugin_descriptor = descriptor(
    c"com.hyperiondaw.test.sidechain",
    c"HyperION Test CLAP Sidechain",
    c"1.0",
    c"Effect that adds a quarter of its sidechain input",
    SIDECHAIN_FEATURES.0.as_ptr(),
);

/// The Sidechain plugin's output is its main input plus this times its sidechain input.
pub const SIDECHAIN_KEY_GAIN: f32 = 0.25;

/// What the Multi Out plugin writes to every channel of its main, `Aux 1` and `Aux 2` ports.
pub const MULTI_OUT_LEVELS: [f32; 3] = [0.5, 0.25, 0.125];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Gain,
    Inspector,
    InspectorMidi,
    Crash,
    MultiOut,
    Sidechain,
}

static PLUGINS: [(&clap_plugin_descriptor, Kind); 6] = [
    (&GAIN_DESC, Kind::Gain),
    (&INSPECTOR_DESC, Kind::Inspector),
    (&INSPECTOR_MIDI_DESC, Kind::InspectorMidi),
    (&CRASH_DESC, Kind::Crash),
    (&MULTI_OUT_DESC, Kind::MultiOut),
    (&SIDECHAIN_DESC, Kind::Sidechain),
];

// ---------------------------------------------------------------------------------------------
// Parameters
// ---------------------------------------------------------------------------------------------

struct ParamDef {
    id: u32,
    name: &'static CStr,
    min: f64,
    max: f64,
    default: f64,
    flags: u32,
}

const AUTO: u32 = CLAP_PARAM_IS_AUTOMATABLE;
const READ_ONLY: u32 = CLAP_PARAM_IS_READONLY;

const fn param(id: u32, name: &'static CStr, max: f64, default: f64, flags: u32) -> ParamDef {
    ParamDef {
        id,
        name,
        min: 0.0,
        max,
        default,
        flags,
    }
}

const fn ctx(index: u32, name: &'static CStr) -> ParamDef {
    param(CTX_BASE + index, name, CTX_SCALE, 0.0, READ_ONLY)
}

static GAIN_PARAMS: [ParamDef; GAIN_PARAM_COUNT] = [
    param(GAIN, c"Gain", 1.0, 1.0, AUTO),
    param(
        BYPASS,
        c"Bypass",
        1.0,
        0.0,
        AUTO | CLAP_PARAM_IS_STEPPED | CLAP_PARAM_IS_BYPASS,
    ),
    param(
        MODE,
        c"Mode",
        3.0,
        0.0,
        AUTO | CLAP_PARAM_IS_STEPPED | CLAP_PARAM_IS_ENUM,
    ),
    param(
        LATENCY,
        c"Latency",
        MAX_LATENCY as f64,
        0.0,
        CLAP_PARAM_IS_STEPPED,
    ),
    param(TICKS, c"Timer ticks", CTX_SCALE, 0.0, READ_ONLY),
    #[cfg(target_os = "linux")]
    param(FD_EVENTS, c"Posix fd events", CTX_SCALE, 0.0, READ_ONLY),
];

static INSPECTOR_PARAMS: [ParamDef; 19] = [
    param(VALUE, c"Value", 1.0, 0.5, AUTO),
    param(STEPS, c"Steps", 10.0, 5.0, AUTO | CLAP_PARAM_IS_STEPPED),
    param(RENAME, c"Rename", 1.0, 0.0, CLAP_PARAM_IS_STEPPED),
    param(ECHO + VALUE, c"Echo value", 1.0, 0.0, READ_ONLY),
    param(
        ECHO + STEPS,
        c"Echo steps",
        10.0,
        0.0,
        READ_ONLY | CLAP_PARAM_IS_STEPPED,
    ),
    ctx(0, c"Tempo"),
    ctx(1, c"Song position (beats)"),
    ctx(2, c"Bar start"),
    ctx(3, c"Loop start"),
    ctx(4, c"Loop end"),
    ctx(5, c"Transport flags"),
    ctx(6, c"Signature numerator"),
    ctx(7, c"Signature denominator"),
    ctx(8, c"Song position (seconds)"),
    ctx(9, c"Steady time"),
    ctx(10, c"Frames"),
    ctx(11, c"Bar number"),
    ctx(12, c"Render mode"),
    ctx(13, c"Resets"),
];

const MODE_NAMES: [&str; 4] = ["Clean", "Warm", "Hot", "Broken"];

/// The cookie the fixture hands out for the parameter at `index` (checked on every event).
fn cookie(index: usize) -> *mut c_void {
    std::ptr::without_provenance_mut(index + 1)
}

// ---------------------------------------------------------------------------------------------
// Plugin object
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct Gui {
    created: bool,
    parent: usize,
    size: (u32, u32),
    scale: f64,
}

/// State touched only by the audio thread (and by activation while the audio thread is idle).
#[derive(Default)]
struct Audio {
    ring: Vec<f32>,
    pos: usize,
}

struct Plugin {
    raw: clap_plugin,
    host: *const clap_host,
    kind: Kind,
    params: &'static [ParamDef],
    values: Vec<AtomicU64>,
    active: AtomicBool,
    latency: AtomicU32,
    pending_latency: AtomicU32,
    ticks: AtomicU32,
    timer: AtomicU32,
    /// Gain (Linux): the pipe registered through `clap.posix-fd-support` (read end, write end).
    #[cfg(target_os = "linux")]
    pipe: Mutex<Option<[i32; 2]>>,
    /// Last `clap_plugin_render.set` mode (`CLAP_RENDER_*`).
    render_mode: AtomicU32,
    /// `clap_plugin.reset` calls so far.
    resets: AtomicU32,
    /// "Value" was renamed (inspector, [`RENAME`]).
    renamed: std::sync::atomic::AtomicBool,
    gui: Mutex<Gui>,
    audio: UnsafeCell<Audio>,
    /// Gain: ARA bindings; each address is the ref the host holds, so they must not move.
    #[allow(clippy::vec_box, reason = "each binding's address must stay put")]
    ara_bindings: Mutex<Vec<Box<ara::Binding>>>,
}

/// The fixture object behind a `clap_plugin` pointer.
///
/// # Safety
/// `plugin` must come from `create_plugin` and not be destroyed yet.
unsafe fn this<'a>(plugin: *const clap_plugin) -> &'a Plugin {
    // SAFETY: per the contract `plugin_data` is the leaked `Box<Plugin>` of this instance.
    unsafe { &*(*plugin).plugin_data.cast::<Plugin>() }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Plugin {
    fn index(&self, id: u32) -> Option<usize> {
        self.params.iter().position(|p| p.id == id)
    }

    fn value(&self, id: u32) -> f64 {
        self.index(id).map_or(0.0, |i| {
            f64::from_bits(self.values[i].load(Ordering::Acquire))
        })
    }

    /// Stores a plain value (clamped); latency changes are applied on the next activation.
    fn set(&self, id: u32, value: f64) {
        let Some(i) = self.index(id) else {
            return;
        };
        let def = &self.params[i];
        let value = if value.is_finite() {
            value.clamp(def.min, def.max)
        } else {
            def.default
        };
        self.values[i].store(value.to_bits(), Ordering::Release);
        if self.kind == Kind::Gain && id == LATENCY {
            let frames = value as u32;
            self.pending_latency.store(frames, Ordering::Release);
            if self.active.load(Ordering::Acquire) && frames != self.latency.load(Ordering::Acquire)
            {
                self.request_restart();
            }
        }
    }

    /// A host extension (thread-safe query), or `None`.
    fn host_ext<T>(&self, id: &CStr) -> Option<&T> {
        // SAFETY: the host outlives every plugin it created.
        let host = unsafe { &*self.host };
        let get = host.get_extension?;
        // SAFETY: valid host and NUL-terminated id.
        let ptr = unsafe { get(self.host, id.as_ptr()) };
        // SAFETY: a non-null result is the extension struct for `id`, valid while the host lives.
        unsafe { ptr.cast::<T>().as_ref() }
    }

    fn request_restart(&self) {
        // SAFETY: the host outlives the plugin; `request_restart` is thread-safe.
        let host = unsafe { &*self.host };
        if let Some(f) = host.request_restart {
            // SAFETY: valid host pointer.
            unsafe { f(self.host) };
        }
    }

    fn request_callback(&self) {
        // SAFETY: as above; `request_callback` is thread-safe.
        let host = unsafe { &*self.host };
        if let Some(f) = host.request_callback {
            // SAFETY: valid host pointer.
            unsafe { f(self.host) };
        }
    }

    fn request_process(&self) {
        // SAFETY: as above; `request_process` is thread-safe.
        let host = unsafe { &*self.host };
        if let Some(f) = host.request_process {
            // SAFETY: valid host pointer.
            unsafe { f(self.host) };
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Raw helpers
// ---------------------------------------------------------------------------------------------

fn copy_name(src: &CStr, dst: &mut [c_char]) {
    let bytes = src.to_bytes();
    let n = bytes.len().min(dst.len().saturating_sub(1));
    for (d, &s) in dst.iter_mut().zip(&bytes[..n]) {
        *d = s as c_char;
    }
    if let Some(end) = dst.get_mut(n) {
        *end = 0;
    }
}

/// Number of events in an input list.
///
/// # Safety
/// `list` must be a valid input list or null.
unsafe fn event_count(list: *const clap_input_events) -> u32 {
    // SAFETY: per the contract.
    let Some(l) = (unsafe { list.as_ref() }) else {
        return 0;
    };
    // SAFETY: the host's callback for its own list.
    l.size.map_or(0, |f| unsafe { f(list) })
}

/// Event `index` of an input list.
///
/// # Safety
/// `list` must be a valid input list; the event lives until the call returns.
unsafe fn event_at<'a>(
    list: *const clap_input_events,
    index: u32,
) -> Option<&'a clap_event_header> {
    // SAFETY: per the contract.
    let l = unsafe { list.as_ref() }?;
    // SAFETY: the host's callback for its own list; null or a valid event.
    l.get.and_then(|f| unsafe { f(list, index).as_ref() })
}

/// Reinterprets an event of a checked type.
///
/// # Safety
/// The header must start an event of type `T` (type and space id checked by the caller).
unsafe fn as_event<T>(header: &clap_event_header) -> &T {
    // SAFETY: per the contract.
    unsafe { &*core::ptr::from_ref(header).cast::<T>() }
}

/// Pushes an event to an output list.
///
/// # Safety
/// `list` must be a valid output list or null; `header` must start a complete event.
unsafe fn push_out(list: *const clap_output_events, header: *const clap_event_header) -> bool {
    // SAFETY: per the contract.
    let Some(l) = (unsafe { list.as_ref() }) else {
        return false;
    };
    // SAFETY: the host copies the event before returning.
    l.try_push.is_some_and(|f| unsafe { f(list, header) })
}

fn header(type_: u16, time: u32, size: usize) -> clap_event_header {
    clap_event_header {
        size: size as u32,
        time,
        space_id: CLAP_CORE_EVENT_SPACE_ID,
        type_,
        flags: 0,
    }
}

/// # Safety
/// `list` as for [`push_out`].
unsafe fn push_param(list: *const clap_output_events, time: u32, id: u32, value: f64) {
    let event = clap_event_param_value {
        header: header(
            CLAP_EVENT_PARAM_VALUE,
            time,
            size_of::<clap_event_param_value>(),
        ),
        param_id: id,
        cookie: core::ptr::null_mut(),
        note_id: -1,
        port_index: -1,
        channel: -1,
        key: -1,
        value,
    };
    // SAFETY: per the contract; the event is complete.
    unsafe { push_out(list, &raw const event.header) };
}

/// # Safety
/// `list` as for [`push_out`].
unsafe fn push_gesture(list: *const clap_output_events, time: u32, id: u32, begin: bool) {
    let type_ = if begin {
        CLAP_EVENT_PARAM_GESTURE_BEGIN
    } else {
        CLAP_EVENT_PARAM_GESTURE_END
    };
    let event = clap_event_param_gesture {
        header: header(type_, time, size_of::<clap_event_param_gesture>()),
        param_id: id,
    };
    // SAFETY: per the contract; the event is complete.
    unsafe { push_out(list, &raw const event.header) };
}

/// Channel `c` of port 0 of `buffers` (`count` ports) as `frames` samples.
///
/// # Safety
/// `buffers` must hold `count` valid 32-bit ports of at least `frames` frames, and no other
/// reference to that channel may be alive.
unsafe fn channel<'a>(
    buffers: *const clap_audio_buffer,
    count: u32,
    c: u32,
    frames: usize,
) -> Option<&'a mut [f32]> {
    if count == 0 {
        return None;
    }
    // SAFETY: per the contract.
    let port = unsafe { buffers.as_ref() }?;
    if c >= port.channel_count || port.data32.is_null() {
        return None;
    }
    // SAFETY: `data32` holds `channel_count` channel pointers.
    let data = unsafe { *port.data32.add(c as usize) };
    if data.is_null() {
        return None;
    }
    // SAFETY: per the contract.
    Some(unsafe { std::slice::from_raw_parts_mut(data, frames) })
}

/// Raises an access violation (the deliberate crash of the crash fixture).
#[cfg(target_os = "windows")]
fn crash() {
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
fn crash() {
    unsafe extern "C" {
        fn raise(signal: i32) -> i32;
    }
    const SIGSEGV: i32 = 11;
    // SAFETY: raising the fault signal is the purpose of this fixture.
    unsafe { raise(SIGSEGV) };
}

/// Aborts the process (the deliberate crash of the crash fixture).
#[cfg(not(any(windows, unix)))]
fn crash() {
    std::process::abort();
}

// ---------------------------------------------------------------------------------------------
// clap_plugin
// ---------------------------------------------------------------------------------------------

unsafe extern "C" fn plugin_init(plugin: *const clap_plugin) -> bool {
    // SAFETY: called by the host with a pointer from `create_plugin`.
    let p = unsafe { this(plugin) };
    if p.kind == Kind::Gain
        && let Some(register) = p
            .host_ext::<clap_host_timer_support>(CLAP_EXT_TIMER_SUPPORT)
            .and_then(|t| t.register_timer)
    {
        let mut id: clap_id = CLAP_INVALID_ID;
        // SAFETY: valid host and out-pointer (main thread).
        if unsafe { register(p.host, TIMER_PERIOD_MS, &raw mut id) } {
            p.timer.store(id, Ordering::Release);
        }
    }
    #[cfg(target_os = "linux")]
    if p.kind == Kind::Gain {
        posix_fd::open(p);
    }
    true
}

unsafe extern "C" fn plugin_destroy(plugin: *const clap_plugin) {
    {
        // SAFETY: as above; the reference ends before the object is freed.
        let p = unsafe { this(plugin) };
        let id = p.timer.load(Ordering::Acquire);
        if id != CLAP_INVALID_ID
            && let Some(unregister) = p
                .host_ext::<clap_host_timer_support>(CLAP_EXT_TIMER_SUPPORT)
                .and_then(|t| t.unregister_timer)
        {
            // SAFETY: valid host (main thread).
            unsafe { unregister(p.host, id) };
        }
        #[cfg(target_os = "linux")]
        posix_fd::close_pipe(p);
    }
    // SAFETY: `plugin_data` is the box leaked by `create_plugin`; the host never uses the plugin
    // after `destroy`.
    drop(unsafe { Box::from_raw((*plugin).plugin_data.cast::<Plugin>()) });
}

/// Seconds the Crash plugin sleeps in `activate` with `HYPERION_TEST_CLAP_CRASH=hang_main`.
pub const HANG_MAIN_SECS: u64 = 20;

fn crash_mode_is(mode: &str) -> bool {
    std::env::var("HYPERION_TEST_CLAP_CRASH").is_ok_and(|v| v == mode)
}

unsafe extern "C" fn plugin_activate(
    plugin: *const clap_plugin,
    _sample_rate: f64,
    _min_frames: u32,
    _max_frames: u32,
) -> bool {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    if p.kind == Kind::Crash && crash_mode_is("hang_main") {
        std::thread::sleep(std::time::Duration::from_secs(HANG_MAIN_SECS));
    }
    let latency = p.pending_latency.load(Ordering::Acquire).min(MAX_LATENCY);
    let changed = p.latency.swap(latency, Ordering::AcqRel) != latency;
    // SAFETY: activation runs on the main thread while the plugin is not processing.
    let audio = unsafe { &mut *p.audio.get() };
    audio.ring = vec![0.0; latency as usize * 2];
    audio.pos = 0;
    p.active.store(true, Ordering::Release);
    if changed
        && let Some(f) = p
            .host_ext::<clap_host_latency>(CLAP_EXT_LATENCY)
            .and_then(|l| l.changed)
    {
        // SAFETY: valid host; latency may be reported during activation.
        unsafe { f(p.host) };
    }
    true
}

unsafe extern "C" fn plugin_deactivate(plugin: *const clap_plugin) {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    p.active.store(false, Ordering::Release);
}

unsafe extern "C" fn plugin_start_processing(_plugin: *const clap_plugin) -> bool {
    true
}

unsafe extern "C" fn plugin_stop_processing(_plugin: *const clap_plugin) {}

unsafe extern "C" fn plugin_reset(plugin: *const clap_plugin) {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    p.resets.fetch_add(1, Ordering::Relaxed);
    // SAFETY: reset runs on the audio thread (or while it is idle).
    let audio = unsafe { &mut *p.audio.get() };
    audio.ring.fill(0.0);
    audio.pos = 0;
}

unsafe extern "C" fn plugin_process(
    plugin: *const clap_plugin,
    process: *const clap_process,
) -> clap_process_status {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    // SAFETY: the host passes a valid process block.
    let Some(process) = (unsafe { process.as_ref() }) else {
        return CLAP_PROCESS_ERROR;
    };
    match p.kind {
        // SAFETY: audio thread; valid block.
        Kind::Gain => unsafe { process_gain(p, process) },
        // SAFETY: audio thread; valid block.
        Kind::Inspector | Kind::InspectorMidi => unsafe { process_inspector(p, process) },
        // SAFETY: audio thread; valid block.
        Kind::MultiOut => unsafe { process_multi_out(process) },
        // SAFETY: audio thread; valid block.
        Kind::Sidechain => unsafe { process_sidechain(process) },
        Kind::Crash => {
            match std::env::var("HYPERION_TEST_CLAP_CRASH").as_deref() {
                Ok("abort") => std::process::abort(),
                Ok("hang") => loop {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                },
                // SAFETY: audio thread; valid block.
                Ok("stall") => return unsafe { process_stall(process) },
                // SAFETY: audio thread; valid block.
                Ok("stall_on_cue") => return unsafe { process_stall_on_cue(process) },
                // SAFETY: audio thread; valid block.
                Ok("hang_main") => return unsafe { process_through(process) },
                _ => crash(),
            }
            CLAP_PROCESS_ERROR
        }
    }
}

/// Multi Out: every channel of output port `b` is [`MULTI_OUT_LEVELS`]`[b]`.
///
/// # Safety
/// Audio thread, valid block.
unsafe fn process_multi_out(process: &clap_process) -> clap_process_status {
    let frames = process.frames_count as usize;
    for (b, level) in MULTI_OUT_LEVELS
        .iter()
        .enumerate()
        .take(process.audio_outputs_count as usize)
    {
        // SAFETY: `audio_outputs` holds `audio_outputs_count` ports.
        let port = unsafe { &*process.audio_outputs.add(b) };
        if port.data32.is_null() {
            continue;
        }
        for c in 0..port.channel_count {
            // SAFETY: `data32` holds `channel_count` channel pointers.
            let out = unsafe { *port.data32.add(c as usize) };
            if !out.is_null() {
                // SAFETY: the host's channel holds `frames` samples.
                unsafe { std::slice::from_raw_parts_mut(out, frames) }.fill(*level);
            }
        }
    }
    CLAP_PROCESS_CONTINUE
}

/// Sidechain: main input plus [`SIDECHAIN_KEY_GAIN`] times the `Sidechain` port, per channel.
/// A missing or empty sidechain port counts as silence.
///
/// # Safety
/// Audio thread, valid block.
unsafe fn process_sidechain(process: &clap_process) -> clap_process_status {
    let frames = process.frames_count as usize;
    for c in 0..2 {
        // SAFETY: valid block; input and output ports are separate buffers.
        let (input, output) = unsafe {
            (
                channel(process.audio_inputs, process.audio_inputs_count, c, frames),
                channel(
                    process.audio_outputs,
                    process.audio_outputs_count,
                    c,
                    frames,
                ),
            )
        };
        let (Some(input), Some(output)) = (input, output) else {
            return CLAP_PROCESS_ERROR;
        };
        let key = if process.audio_inputs_count >= 2 {
            // SAFETY: port 1 exists when the count says so; same contract as port 0.
            unsafe {
                channel(
                    process.audio_inputs.add(1),
                    process.audio_inputs_count - 1,
                    c,
                    frames,
                )
            }
        } else {
            None
        };
        for (n, (o, i)) in output.iter_mut().zip(input.iter()).enumerate() {
            *o = i + key.as_ref().map_or(0.0, |k| k[n] * SIDECHAIN_KEY_GAIN);
        }
    }
    CLAP_PROCESS_CONTINUE
}

/// Gain of the Crash plugin in `stall` mode.
pub const STALL_GAIN: f32 = 0.5;
/// The `process` call (1-based) in which the Crash plugin stalls in `stall` mode.
pub const STALL_CALL: u32 = 8;
/// How long the stall lasts.
pub const STALL_MS: u64 = 25;
/// The input level (first sample of the block) that makes `stall_on_cue` sleep.
pub const STALL_CUE: f32 = 2.0;
/// Overrides [`STALL_MS`].
const STALL_MS_ENV: &str = "HYPERION_TEST_CLAP_STALL_MS";

/// The sleep of a stalled `process` call.
fn stall() {
    let ms = std::env::var(STALL_MS_ENV)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(STALL_MS);
    std::thread::sleep(std::time::Duration::from_millis(ms));
}

/// Crash plugin in `stall` mode: input times [`STALL_GAIN`], one long sleep.
///
/// # Safety
/// Audio thread, valid block.
unsafe fn process_stall(process: &clap_process) -> clap_process_status {
    static CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if call == STALL_CALL {
        stall();
    }
    // SAFETY: as this function.
    unsafe { copy_scaled(process, STALL_GAIN) }
}

/// Crash plugin in `stall_on_cue` mode: input times [`STALL_GAIN`], a long sleep on a cue.
///
/// # Safety
/// Audio thread, valid block.
unsafe fn process_stall_on_cue(process: &clap_process) -> clap_process_status {
    let frames = process.frames_count as usize;
    // SAFETY: valid block; the slice is dropped before the block is written.
    let cue = unsafe { channel(process.audio_inputs, process.audio_inputs_count, 0, frames) }
        .and_then(|input| input.first().copied())
        .is_some_and(|first| first >= STALL_CUE);
    if cue {
        stall();
    }
    // SAFETY: as this function.
    unsafe { copy_scaled(process, STALL_GAIN) }
}

/// Crash plugin in `hang_main` mode: its input, unchanged.
///
/// # Safety
/// Audio thread, valid block.
unsafe fn process_through(process: &clap_process) -> clap_process_status {
    // SAFETY: as this function.
    unsafe { copy_scaled(process, 1.0) }
}

/// Stereo input times `gain` to the stereo output.
///
/// # Safety
/// Audio thread, valid block.
unsafe fn copy_scaled(process: &clap_process, gain: f32) -> clap_process_status {
    let frames = process.frames_count as usize;
    for c in 0..2 {
        // SAFETY: valid block; input and output ports are separate buffers.
        let (input, output) = unsafe {
            (
                channel(process.audio_inputs, process.audio_inputs_count, c, frames),
                channel(
                    process.audio_outputs,
                    process.audio_outputs_count,
                    c,
                    frames,
                ),
            )
        };
        let (Some(input), Some(output)) = (input, output) else {
            return CLAP_PROCESS_ERROR;
        };
        for (o, i) in output.iter_mut().zip(input.iter()) {
            *o = i * gain;
        }
    }
    CLAP_PROCESS_CONTINUE
}

/// Gain with sample-accurate automation, bypass and a delay line of the reported latency.
///
/// # Safety
/// Audio thread, valid block.
unsafe fn process_gain(p: &Plugin, process: &clap_process) -> clap_process_status {
    let frames = process.frames_count as usize;
    // SAFETY: the audio state belongs to the audio thread.
    let audio = unsafe { &mut *p.audio.get() };
    let mut start = 0;
    // SAFETY: valid block (input and output ports are separate buffers).
    let channels = unsafe {
        [
            channel(process.audio_inputs, process.audio_inputs_count, 0, frames),
            channel(process.audio_inputs, process.audio_inputs_count, 1, frames),
            channel(
                process.audio_outputs,
                process.audio_outputs_count,
                0,
                frames,
            ),
            channel(
                process.audio_outputs,
                process.audio_outputs_count,
                1,
                frames,
            ),
        ]
    };
    let [Some(in_l), Some(in_r), Some(out_l), Some(out_r)] = channels else {
        return CLAP_PROCESS_ERROR;
    };
    let mut render = |p: &Plugin, audio: &mut Audio, from: usize, to: usize| {
        let gain = if p.value(BYPASS) >= 0.5 {
            1.0
        } else {
            p.value(GAIN) as f32
        };
        let latency = audio.ring.len() / 2;
        for s in from..to {
            let (l, r) = (in_l[s] * gain, in_r[s] * gain);
            if latency == 0 {
                out_l[s] = l;
                out_r[s] = r;
            } else {
                let i = audio.pos * 2;
                out_l[s] = audio.ring[i];
                out_r[s] = audio.ring[i + 1];
                audio.ring[i] = l;
                audio.ring[i + 1] = r;
                audio.pos = (audio.pos + 1) % latency;
            }
        }
    };
    // SAFETY: valid input list for this block.
    let count = unsafe { event_count(process.in_events) };
    for i in 0..count {
        // SAFETY: as above.
        let Some(h) = (unsafe { event_at(process.in_events, i) }) else {
            continue;
        };
        let time = (h.time as usize).min(frames);
        render(p, audio, start, time);
        start = time;
        if h.space_id == CLAP_CORE_EVENT_SPACE_ID && h.type_ == CLAP_EVENT_PARAM_VALUE {
            // SAFETY: type checked.
            let e = unsafe { as_event::<clap_event_param_value>(h) };
            let tail_before = gain_tail(p);
            p.set(e.param_id, e.value);
            // The tail follows the mode: tell the host while running (`clap_host_tail.changed`).
            if gain_tail(p) != tail_before
                && let Some(f) = p
                    .host_ext::<clap_host_tail>(CLAP_EXT_TAIL)
                    .and_then(|t| t.changed)
            {
                // SAFETY: valid host; `changed` is an audio-thread call.
                unsafe { f(p.host) };
            }
        }
    }
    render(p, audio, start, frames);
    if p.value(MODE) >= 3.0 {
        return CLAP_PROCESS_ERROR;
    }
    CLAP_PROCESS_CONTINUE
}

/// Echoes events and parameter changes, reports the transport and renders note-on velocities.
///
/// # Safety
/// Audio thread, valid block.
unsafe fn process_inspector(p: &Plugin, process: &clap_process) -> clap_process_status {
    let frames = process.frames_count as usize;
    let out = process.out_events;
    // SAFETY: valid block.
    let mut left = unsafe {
        channel(
            process.audio_outputs,
            process.audio_outputs_count,
            0,
            frames,
        )
    };
    // SAFETY: valid block; a different channel.
    let right = unsafe {
        channel(
            process.audio_outputs,
            process.audio_outputs_count,
            1,
            frames,
        )
    };
    if let Some(right) = right {
        right.fill(0.0);
    }
    if let Some(left) = left.as_deref_mut() {
        left.fill(0.0);
    }
    let mut impulse = |time: u32, value: f64| {
        if let Some(sample) = left.as_deref_mut().and_then(|l| l.get_mut(time as usize)) {
            *sample = value as f32;
        }
    };

    // SAFETY: the host passes a valid transport or null.
    if let Some(t) = unsafe { process.transport.as_ref() } {
        let beats = |v: i64| v as f64 / CLAP_BEATTIME_FACTOR as f64;
        let context = [
            t.tempo,
            beats(t.song_pos_beats),
            beats(t.bar_start),
            beats(t.loop_start_beats),
            beats(t.loop_end_beats),
            f64::from(t.flags),
            f64::from(t.tsig_num),
            f64::from(t.tsig_denom),
            t.song_pos_seconds as f64 / CLAP_SECTIME_FACTOR as f64,
            process.steady_time as f64,
            f64::from(process.frames_count),
            f64::from(t.bar_number),
            f64::from(p.render_mode.load(Ordering::Relaxed)),
            f64::from(p.resets.load(Ordering::Relaxed)),
        ];
        for (i, value) in (0u32..).zip(context) {
            // SAFETY: valid output list.
            unsafe { push_param(out, 0, CTX_BASE + i, value.max(0.0)) };
            if odd("values") {
                // SAFETY: as above.
                unsafe { push_param(out, 0, CTX_BASE + i, f64::NAN) };
            }
        }
    }

    // SAFETY: valid input list for this block.
    let count = unsafe { event_count(process.in_events) };
    for i in 0..count {
        // SAFETY: as above.
        let Some(h) = (unsafe { event_at(process.in_events, i) }) else {
            continue;
        };
        if h.space_id != CLAP_CORE_EVENT_SPACE_ID {
            continue;
        }
        match h.type_ {
            CLAP_EVENT_PARAM_VALUE => {
                // SAFETY: type checked.
                let e = unsafe { as_event::<clap_event_param_value>(h) };
                let Some(index) = p.index(e.param_id) else {
                    continue;
                };
                if e.cookie != cookie(index) || e.param_id > STEPS {
                    continue;
                }
                p.set(e.param_id, e.value);
                // SAFETY: valid output list.
                unsafe { push_param(out, h.time, ECHO + e.param_id, e.value) };
                if e.param_id == STEPS {
                    let value = e.value / 10.0;
                    p.set(VALUE, value);
                    // SAFETY: valid output list.
                    unsafe {
                        push_gesture(out, h.time, VALUE, true);
                        push_param(out, h.time, VALUE, value);
                        push_gesture(out, h.time, VALUE, false);
                        // Reports the value it took back on the same parameter, as some plugins
                        // do: an echo of the host's write that the host must not report.
                        push_param(out, h.time, STEPS, e.value);
                    }
                }
            }
            CLAP_EVENT_NOTE_ON => {
                // SAFETY: type checked.
                let e = unsafe { as_event::<clap_event_note>(h) };
                impulse(h.time, e.velocity);
                // SAFETY: valid output list; the event is complete.
                unsafe { push_out(out, h) };
            }
            CLAP_EVENT_MIDI => {
                // SAFETY: type checked.
                let e = unsafe { as_event::<clap_event_midi>(h) };
                if e.data[0] & 0xF0 == 0x90 && e.data[2] > 0 {
                    impulse(h.time, f64::from(e.data[2]) / 127.0);
                }
                // SAFETY: valid output list; the event is complete.
                unsafe { push_out(out, h) };
            }
            CLAP_EVENT_NOTE_OFF
            | CLAP_EVENT_NOTE_CHOKE
            | CLAP_EVENT_NOTE_EXPRESSION
            | CLAP_EVENT_MIDI2 => {
                // SAFETY: valid output list; the event is complete.
                unsafe { push_out(out, h) };
            }
            _ => {}
        }
    }
    CLAP_PROCESS_CONTINUE
}

unsafe extern "C" fn plugin_get_extension(
    plugin: *const clap_plugin,
    id: *const c_char,
) -> *const c_void {
    if id.is_null() {
        return core::ptr::null();
    }
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    // SAFETY: the host passes a NUL-terminated id.
    let id = unsafe { CStr::from_ptr(id) };
    let gain = p.kind == Kind::Gain;
    let inspector = matches!(p.kind, Kind::Inspector | Kind::InspectorMidi);
    #[cfg(target_os = "linux")]
    if gain && id == posix_fd::CLAP_EXT_POSIX_FD_SUPPORT {
        return (&raw const posix_fd::EXT).cast();
    }
    let table: [(bool, &CStr, *const c_void); 11] = [
        (true, CLAP_EXT_AUDIO_PORTS, (&raw const AUDIO_PORTS).cast()),
        (
            inspector,
            CLAP_EXT_NOTE_PORTS,
            (&raw const NOTE_PORTS).cast(),
        ),
        (
            gain || inspector,
            CLAP_EXT_PARAMS,
            (&raw const PARAMS).cast(),
        ),
        (gain, CLAP_EXT_STATE, (&raw const STATE).cast()),
        (gain, CLAP_EXT_LATENCY, (&raw const LATENCY_EXT).cast()),
        (gain || inspector, CLAP_EXT_TAIL, (&raw const TAIL).cast()),
        (gain, CLAP_EXT_GUI, (&raw const GUI).cast()),
        (gain, CLAP_EXT_TIMER_SUPPORT, (&raw const TIMER).cast()),
        (inspector, CLAP_EXT_RENDER, (&raw const RENDER).cast()),
        (gain, CLAP_EXT_PRESET_LOAD, (&raw const PRESET_LOAD).cast()),
        (
            gain,
            c"org.ara-audio.ara.pluginextension/2",
            (&raw const ARA_EXTENSION).cast(),
        ),
    ];
    table
        .iter()
        .find(|(enabled, name, _)| *enabled && *name == id)
        .map_or(core::ptr::null(), |(_, _, ext)| *ext)
}

unsafe extern "C" fn plugin_on_main_thread(plugin: *const clap_plugin) {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    if p.kind == Kind::Gain
        && let Some(f) = p
            .host_ext::<clap_host_state>(CLAP_EXT_STATE)
            .and_then(|s| s.mark_dirty)
    {
        // SAFETY: valid host (main thread).
        unsafe { f(p.host) };
    }
}

// ---------------------------------------------------------------------------------------------
// Extensions
// ---------------------------------------------------------------------------------------------

static AUDIO_PORTS: clap_plugin_audio_ports = clap_plugin_audio_ports {
    count: Some(audio_ports_count),
    get: Some(audio_ports_get),
};

unsafe extern "C" fn audio_ports_count(plugin: *const clap_plugin, is_input: bool) -> u32 {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    match (p.kind, is_input) {
        (Kind::Inspector | Kind::InspectorMidi | Kind::MultiOut, true) => 0,
        (Kind::MultiOut, false) => 3,
        (Kind::Sidechain, true) => 2,
        _ => 1,
    }
}

unsafe extern "C" fn audio_ports_get(
    plugin: *const clap_plugin,
    index: u32,
    is_input: bool,
    info: *mut clap_audio_port_info,
) -> bool {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    // SAFETY: as above.
    if index >= unsafe { audio_ports_count(plugin, is_input) } {
        return false;
    }
    // SAFETY: the host passes a valid out-pointer or null.
    let Some(info) = (unsafe { info.as_mut() }) else {
        return false;
    };
    info.id = match (is_input, index) {
        (true, 0) => 0,
        (true, _) => 50 + index,
        (false, _) => 1 + index,
    };
    let name = match (p.kind, is_input, index) {
        (Kind::Sidechain, true, 1) => c"Sidechain",
        // Empty on purpose: the host names it "Input 1".
        (_, true, _) => c"",
        (Kind::Inspector | Kind::InspectorMidi, false, _) => c"Synth Out",
        (Kind::MultiOut, false, 1) => c"Aux 1",
        (Kind::MultiOut, false, 2) => c"Aux 2",
        (_, false, _) => c"Main Out",
    };
    copy_name(name, &mut info.name);
    let mono = p.kind == Kind::MultiOut && !is_input && index == 2;
    info.flags = if index == 0 {
        CLAP_AUDIO_PORT_IS_MAIN
    } else {
        0
    };
    info.channel_count = if mono { 1 } else { 2 };
    info.port_type = if mono {
        CLAP_PORT_MONO.as_ptr()
    } else {
        CLAP_PORT_STEREO.as_ptr()
    };
    info.in_place_pair = CLAP_INVALID_ID;
    true
}

static NOTE_PORTS: clap_plugin_note_ports = clap_plugin_note_ports {
    count: Some(note_ports_count),
    get: Some(note_ports_get),
};

unsafe extern "C" fn note_ports_count(_plugin: *const clap_plugin, _is_input: bool) -> u32 {
    1
}

unsafe extern "C" fn note_ports_get(
    plugin: *const clap_plugin,
    index: u32,
    is_input: bool,
    info: *mut clap_note_port_info,
) -> bool {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    // SAFETY: valid out-pointer or null.
    let Some(info) = (unsafe { info.as_mut() }) else {
        return false;
    };
    if index != 0 {
        return false;
    }
    info.id = u32::from(!is_input);
    (info.supported_dialects, info.preferred_dialect) = if p.kind == Kind::InspectorMidi {
        (
            CLAP_NOTE_DIALECT_MIDI | CLAP_NOTE_DIALECT_MIDI_MPE,
            CLAP_NOTE_DIALECT_MIDI,
        )
    } else {
        (
            CLAP_NOTE_DIALECT_CLAP | CLAP_NOTE_DIALECT_MIDI,
            CLAP_NOTE_DIALECT_CLAP,
        )
    };
    copy_name(
        if is_input { c"Notes In" } else { c"Notes Out" },
        &mut info.name,
    );
    true
}

static PARAMS: clap_plugin_params = clap_plugin_params {
    count: Some(params_count),
    get_info: Some(params_get_info),
    get_value: Some(params_get_value),
    value_to_text: Some(params_value_to_text),
    text_to_value: Some(params_text_to_value),
    flush: Some(params_flush),
};

unsafe extern "C" fn params_count(plugin: *const clap_plugin) -> u32 {
    if odd("counts") {
        return u32::MAX;
    }
    // SAFETY: as above.
    unsafe { this(plugin) }.params.len() as u32
}

unsafe extern "C" fn params_get_info(
    plugin: *const clap_plugin,
    index: u32,
    info: *mut clap_param_info,
) -> bool {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    let Some(def) = p.params.get(index as usize) else {
        return false;
    };
    // SAFETY: valid out-pointer or null.
    let Some(info) = (unsafe { info.as_mut() }) else {
        return false;
    };
    info.id = def.id;
    info.flags = def.flags;
    info.cookie = cookie(index as usize);
    let renamed = def.id == VALUE
        && matches!(p.kind, Kind::Inspector | Kind::InspectorMidi)
        && p.renamed.load(Ordering::Relaxed);
    copy_name(if renamed { c"Value B" } else { def.name }, &mut info.name);
    let module = if (CTX_BASE..ECHO).contains(&def.id) {
        c"Context"
    } else {
        c""
    };
    copy_name(module, &mut info.module);
    info.min_value = def.min;
    info.max_value = def.max;
    info.default_value = def.default;
    true
}

unsafe extern "C" fn params_get_value(
    plugin: *const clap_plugin,
    id: clap_id,
    out: *mut f64,
) -> bool {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    if out.is_null() || p.index(id).is_none() {
        return false;
    }
    let value = if odd("values") { f64::NAN } else { p.value(id) };
    // SAFETY: valid out-pointer.
    unsafe { out.write(value) };
    true
}

unsafe extern "C" fn params_value_to_text(
    plugin: *const clap_plugin,
    id: clap_id,
    value: f64,
    out: *mut c_char,
    capacity: u32,
) -> bool {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    if p.kind != Kind::Gain || out.is_null() || capacity == 0 {
        return false;
    }
    let text = match id {
        GAIN => format!("{value:.2} x"),
        MODE => MODE_NAMES
            .get(value.round().clamp(0.0, 3.0) as usize)
            .map_or_else(String::new, |s| (*s).to_owned()),
        _ => return false,
    };
    // SAFETY: the host gives `capacity` writable bytes at `out`.
    let dst = unsafe { std::slice::from_raw_parts_mut(out.cast::<u8>(), capacity as usize) };
    let n = text.len().min(dst.len() - 1);
    dst[..n].copy_from_slice(&text.as_bytes()[..n]);
    dst[n] = 0;
    true
}

/// The reverse of [`params_value_to_text`] for Gain: "0.25 x" (or a bare number) and the
/// mode names; plain values.
unsafe extern "C" fn params_text_to_value(
    plugin: *const clap_plugin,
    id: clap_id,
    text: *const c_char,
    out: *mut f64,
) -> bool {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    if p.kind != Kind::Gain || text.is_null() || out.is_null() {
        return false;
    }
    // SAFETY: the host passes a NUL-terminated string.
    let Ok(text) = unsafe { CStr::from_ptr(text) }.to_str() else {
        return false;
    };
    let text = text.trim();
    let value = match id {
        GAIN => text
            .strip_suffix('x')
            .unwrap_or(text)
            .trim()
            .parse::<f64>()
            .ok(),
        MODE => MODE_NAMES
            .iter()
            .position(|m| m.eq_ignore_ascii_case(text))
            .map(|i| i as f64),
        _ => None,
    };
    match value {
        Some(v) if v.is_finite() => {
            // SAFETY: checked non-null.
            unsafe { *out = v };
            true
        }
        _ => false,
    }
}

unsafe extern "C" fn params_flush(
    plugin: *const clap_plugin,
    in_events: *const clap_input_events,
    _out_events: *const clap_output_events,
) {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    // SAFETY: valid input list.
    let count = unsafe { event_count(in_events) };
    for i in 0..count {
        // SAFETY: as above.
        let Some(h) = (unsafe { event_at(in_events, i) }) else {
            continue;
        };
        if h.space_id == CLAP_CORE_EVENT_SPACE_ID && h.type_ == CLAP_EVENT_PARAM_VALUE {
            // SAFETY: type checked.
            let e = unsafe { as_event::<clap_event_param_value>(h) };
            p.set(e.param_id, e.value);
            if matches!(p.kind, Kind::Inspector | Kind::InspectorMidi)
                && e.param_id == RENAME
                && e.value >= 0.5
                && !p.renamed.swap(true, Ordering::Relaxed)
                && let Some(rescan) = p
                    .host_ext::<clap_host_params>(CLAP_EXT_PARAMS)
                    .and_then(|h| h.rescan)
            {
                // SAFETY: valid host; the fixture's tests flush on the main thread while the
                // plugin is inactive.
                unsafe { rescan(p.host, CLAP_PARAM_RESCAN_INFO) };
            }
        }
    }
}

static STATE: clap_plugin_state = clap_plugin_state {
    save: Some(state_save),
    load: Some(state_load),
};

/// Gain state: magic, version (u32 LE), then gain, bypass, mode, latency as f64 LE.
unsafe extern "C" fn state_save(plugin: *const clap_plugin, stream: *const clap_ostream) -> bool {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    let mut bytes = Vec::with_capacity(STATE_LEN);
    bytes.extend_from_slice(STATE_MAGIC);
    bytes.extend_from_slice(&STATE_VERSION.to_le_bytes());
    for id in [GAIN, BYPASS, MODE, LATENCY] {
        bytes.extend_from_slice(&p.value(id).to_le_bytes());
    }
    if odd("huge-state") {
        bytes.resize(HUGE_STATE, 0);
    }
    // SAFETY: valid stream or null.
    let Some(write) = (unsafe { stream.as_ref() }).and_then(|s| s.write) else {
        return false;
    };
    let mut rest = bytes.as_slice();
    while !rest.is_empty() {
        // SAFETY: valid stream; `rest` is readable.
        let n = unsafe { write(stream, rest.as_ptr().cast(), rest.len() as u64) };
        let Ok(n) = usize::try_from(n) else {
            return false;
        };
        if n == 0 || n > rest.len() {
            return false;
        }
        rest = &rest[n..];
    }
    true
}

unsafe extern "C" fn state_load(plugin: *const clap_plugin, stream: *const clap_istream) -> bool {
    // A heavy instrument loading a large patch (sandbox control-call timeouts).
    if let Some(ms) = std::env::var(SLOW_STATE_ENV)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    // SAFETY: valid stream or null.
    let Some(read) = (unsafe { stream.as_ref() }).and_then(|s| s.read) else {
        return false;
    };
    let mut data = Vec::new();
    let mut chunk = [0u8; 16];
    loop {
        // SAFETY: valid stream; `chunk` is writable.
        let n = unsafe { read(stream, chunk.as_mut_ptr().cast(), chunk.len() as u64) };
        let Ok(n) = usize::try_from(n) else {
            return false;
        };
        if n == 0 {
            break;
        }
        data.extend_from_slice(&chunk[..n.min(chunk.len())]);
        if data.len() > 4096 {
            return false;
        }
    }
    if data.len() != STATE_LEN
        || &data[..4] != STATE_MAGIC
        || data[4..8] != STATE_VERSION.to_le_bytes()
    {
        return false;
    }
    for (k, id) in [GAIN, BYPASS, MODE, LATENCY].into_iter().enumerate() {
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&data[8 + k * 8..16 + k * 8]);
        p.set(id, f64::from_le_bytes(bytes));
    }
    true
}

static LATENCY_EXT: clap_plugin_latency = clap_plugin_latency {
    get: Some(latency_get),
};

unsafe extern "C" fn latency_get(plugin: *const clap_plugin) -> u32 {
    // SAFETY: as above.
    unsafe { this(plugin) }.latency.load(Ordering::Acquire)
}

static TAIL: clap_plugin_tail = clap_plugin_tail {
    get: Some(tail_get),
};

unsafe extern "C" fn tail_get(plugin: *const clap_plugin) -> u32 {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    match p.kind {
        Kind::Gain => gain_tail(p),
        _ => u32::MAX,
    }
}

/// Gain's tail: [`GAIN_TAIL`] times one more than the mode (the mode is `0..=3`).
fn gain_tail(p: &Plugin) -> u32 {
    GAIN_TAIL * (p.value(MODE).clamp(0.0, 3.0) as u32 + 1)
}

static RENDER: clap_plugin_render = clap_plugin_render {
    has_hard_realtime_requirement: Some(render_hard_realtime),
    set: Some(render_set),
};

unsafe extern "C" fn render_hard_realtime(_plugin: *const clap_plugin) -> bool {
    false
}

unsafe extern "C" fn render_set(plugin: *const clap_plugin, mode: clap_plugin_render_mode) -> bool {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    if p.active.load(Ordering::Acquire) {
        // The mode may only change while the plugin is deactivated.
        return false;
    }
    match u32::try_from(mode) {
        Ok(m) if mode == CLAP_RENDER_REALTIME || mode == CLAP_RENDER_OFFLINE => {
            p.render_mode.store(m, Ordering::Relaxed);
            true
        }
        _ => false,
    }
}

/// `clap.posix-fd-support` of Gain (Linux): a pipe with one waiting byte, see [`FD_EVENTS`].
#[cfg(target_os = "linux")]
mod posix_fd {
    use core::ffi::{c_int, c_void};

    pub(super) use clap_sys::ext::posix_fd_support::CLAP_EXT_POSIX_FD_SUPPORT;
    use clap_sys::ext::posix_fd_support::{
        CLAP_POSIX_FD_READ, clap_host_posix_fd_support, clap_plugin_posix_fd_support,
        clap_posix_fd_flags,
    };
    use clap_sys::plugin::clap_plugin;

    use super::{
        CLAP_EXT_PARAMS, CLAP_PARAM_RESCAN_VALUES, FD_EVENTS, Plugin, clap_host_params, lock, this,
    };

    unsafe extern "C" {
        fn pipe(fds: *mut c_int) -> c_int;
        fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
        fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
        fn close(fd: c_int) -> c_int;
    }

    pub(super) static EXT: clap_plugin_posix_fd_support =
        clap_plugin_posix_fd_support { on_fd: Some(on_fd) };

    fn host(p: &Plugin) -> Option<&clap_host_posix_fd_support> {
        p.host_ext::<clap_host_posix_fd_support>(CLAP_EXT_POSIX_FD_SUPPORT)
    }

    /// Opens the pipe, puts one byte in it and registers its read end (main thread, `init`).
    pub(super) fn open(p: &Plugin) {
        let Some(register) = host(p).and_then(|h| h.register_fd) else {
            return;
        };
        let mut fds: [c_int; 2] = [-1, -1];
        // SAFETY: `fds` has room for the two descriptors `pipe` returns.
        if unsafe { pipe(fds.as_mut_ptr()) } != 0 {
            return;
        }
        let byte = 1_u8;
        // SAFETY: writes one byte of a live local to the pipe's write end.
        let written = unsafe { write(fds[1], (&raw const byte).cast(), 1) };
        // SAFETY: valid host and descriptor (main thread).
        if written == 1 && unsafe { register(p.host, fds[0], CLAP_POSIX_FD_READ) } {
            *lock(&p.pipe) = Some(fds);
        } else {
            close_both(fds);
        }
    }

    /// Unregisters and closes the pipe (main thread, `destroy`).
    pub(super) fn close_pipe(p: &Plugin) {
        let Some(fds) = lock(&p.pipe).take() else {
            return;
        };
        if let Some(unregister) = host(p).and_then(|h| h.unregister_fd) {
            // SAFETY: valid host (main thread).
            unsafe { unregister(p.host, fds[0]) };
        }
        close_both(fds);
    }

    fn close_both(fds: [c_int; 2]) {
        for fd in fds {
            if fd >= 0 {
                // SAFETY: closes a descriptor this plugin opened and no longer uses.
                unsafe { close(fd) };
            }
        }
    }

    unsafe extern "C" fn on_fd(plugin: *const clap_plugin, fd: i32, flags: clap_posix_fd_flags) {
        // SAFETY: called by the host with a pointer from `create_plugin` (main thread).
        let p = unsafe { this(plugin) };
        let ours = matches!(*lock(&p.pipe), Some([read_end, _]) if read_end == fd);
        if !ours || flags & CLAP_POSIX_FD_READ == 0 {
            return;
        }
        let mut buf = [0_u8; 64];
        // SAFETY: reads into a live local buffer; the host reported the descriptor readable, so
        // this does not block.
        unsafe { read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        p.set(FD_EVENTS, p.value(FD_EVENTS) + 1.0);
        if let Some(rescan) = p
            .host_ext::<clap_host_params>(CLAP_EXT_PARAMS)
            .and_then(|h| h.rescan)
        {
            // SAFETY: valid host (main thread).
            unsafe { rescan(p.host, CLAP_PARAM_RESCAN_VALUES) };
        }
    }
}

static TIMER: clap_plugin_timer_support = clap_plugin_timer_support {
    on_timer: Some(timer_on_timer),
};

unsafe extern "C" fn timer_on_timer(plugin: *const clap_plugin, id: clap_id) {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    if id != p.timer.load(Ordering::Acquire) {
        return;
    }
    let ticks = p.ticks.fetch_add(1, Ordering::AcqRel) + 1;
    p.set(TICKS, f64::from(ticks));
    if let Some(rescan) = p
        .host_ext::<clap_host_params>(CLAP_EXT_PARAMS)
        .and_then(|h| h.rescan)
    {
        // SAFETY: valid host (main thread).
        unsafe { rescan(p.host, CLAP_PARAM_RESCAN_VALUES) };
    }
    if ticks == 1 {
        p.request_callback();
        // As an editor keyboard does when it queued a note for the audio thread.
        p.request_process();
    }
}

// ---------------------------------------------------------------------------------------------
// GUI (no real window: the fixture records what the host asked for)
// ---------------------------------------------------------------------------------------------

static GUI: clap_plugin_gui = clap_plugin_gui {
    is_api_supported: Some(gui_is_api_supported),
    get_preferred_api: Some(gui_get_preferred_api),
    create: Some(gui_create),
    destroy: Some(gui_destroy),
    set_scale: Some(gui_set_scale),
    get_size: Some(gui_get_size),
    can_resize: Some(gui_can_resize),
    get_resize_hints: Some(gui_get_resize_hints),
    adjust_size: Some(gui_adjust_size),
    set_size: Some(gui_set_size),
    set_parent: Some(gui_set_parent),
    set_transient: Some(gui_set_transient),
    suggest_title: Some(gui_suggest_title),
    show: Some(gui_show),
    hide: Some(gui_hide),
};

fn native_api() -> &'static CStr {
    if cfg!(target_os = "windows") {
        CLAP_WINDOW_API_WIN32
    } else if cfg!(target_os = "macos") {
        CLAP_WINDOW_API_COCOA
    } else {
        CLAP_WINDOW_API_X11
    }
}

/// # Safety
/// `api` must be null or NUL-terminated.
unsafe fn is_native(api: *const c_char, floating: bool) -> bool {
    // SAFETY: per the contract.
    !floating && !api.is_null() && unsafe { CStr::from_ptr(api) } == native_api()
}

unsafe extern "C" fn gui_is_api_supported(
    _plugin: *const clap_plugin,
    api: *const c_char,
    floating: bool,
) -> bool {
    // SAFETY: the host passes a NUL-terminated api name.
    unsafe { is_native(api, floating) }
}

unsafe extern "C" fn gui_get_preferred_api(
    _plugin: *const clap_plugin,
    api: *mut *const c_char,
    floating: *mut bool,
) -> bool {
    if api.is_null() || floating.is_null() {
        return false;
    }
    // SAFETY: valid out-pointers.
    unsafe {
        api.write(native_api().as_ptr());
        floating.write(false);
    }
    true
}

unsafe extern "C" fn gui_create(
    plugin: *const clap_plugin,
    api: *const c_char,
    floating: bool,
) -> bool {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    // SAFETY: NUL-terminated api name.
    if !unsafe { is_native(api, floating) } {
        return false;
    }
    let mut gui = lock(&p.gui);
    if gui.created {
        return false;
    }
    *gui = Gui {
        created: true,
        parent: 0,
        size: GUI_SIZE,
        scale: 1.0,
    };
    true
}

unsafe extern "C" fn gui_destroy(plugin: *const clap_plugin) {
    // SAFETY: as above.
    *lock(&unsafe { this(plugin) }.gui) = Gui::default();
}

unsafe extern "C" fn gui_set_scale(plugin: *const clap_plugin, scale: f64) -> bool {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    let size = {
        let mut gui = lock(&p.gui);
        if !gui.created {
            return false;
        }
        gui.scale = scale;
        gui.size
    };
    // Like a plugin that re-lays itself out: ask the host to confirm the current size.
    if let Some(f) = p
        .host_ext::<clap_host_gui>(CLAP_EXT_GUI)
        .and_then(|g| g.request_resize)
    {
        // SAFETY: valid host (main thread).
        unsafe { f(p.host, size.0, size.1) };
    }
    true
}

unsafe extern "C" fn gui_get_size(
    plugin: *const clap_plugin,
    width: *mut u32,
    height: *mut u32,
) -> bool {
    // SAFETY: as above.
    let gui = lock(&unsafe { this(plugin) }.gui);
    if !gui.created || width.is_null() || height.is_null() {
        return false;
    }
    // SAFETY: valid out-pointers.
    unsafe {
        width.write(gui.size.0);
        height.write(gui.size.1);
    }
    true
}

unsafe extern "C" fn gui_can_resize(_plugin: *const clap_plugin) -> bool {
    true
}

unsafe extern "C" fn gui_get_resize_hints(
    _plugin: *const clap_plugin,
    hints: *mut clap_gui_resize_hints,
) -> bool {
    if hints.is_null() {
        return false;
    }
    // SAFETY: valid out-pointer.
    unsafe {
        hints.write(clap_gui_resize_hints {
            can_resize_horizontally: true,
            can_resize_vertically: true,
            preserve_aspect_ratio: false,
            aspect_ratio_width: 0,
            aspect_ratio_height: 0,
        });
    }
    true
}

unsafe extern "C" fn gui_adjust_size(
    _plugin: *const clap_plugin,
    width: *mut u32,
    height: *mut u32,
) -> bool {
    if width.is_null() || height.is_null() {
        return false;
    }
    // SAFETY: valid in/out pointers.
    unsafe {
        width.write(width.read().max(GUI_MIN.0));
        height.write(height.read().max(GUI_MIN.1));
    }
    true
}

unsafe extern "C" fn gui_set_size(plugin: *const clap_plugin, width: u32, height: u32) -> bool {
    // SAFETY: as above.
    let mut gui = lock(&unsafe { this(plugin) }.gui);
    if !gui.created || width < GUI_MIN.0 || height < GUI_MIN.1 {
        return false;
    }
    gui.size = (width, height);
    true
}

unsafe extern "C" fn gui_set_parent(
    plugin: *const clap_plugin,
    window: *const clap_window,
) -> bool {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    // SAFETY: valid window or null.
    let Some(window) = (unsafe { window.as_ref() }) else {
        return false;
    };
    // SAFETY: NUL-terminated api name.
    if !unsafe { is_native(window.api, false) } {
        return false;
    }
    // SAFETY: every variant of the handle union is pointer-sized plain data.
    let handle = unsafe { window.specific.ptr } as usize;
    let mut gui = lock(&p.gui);
    if !gui.created || handle == 0 {
        return false;
    }
    gui.parent = handle;
    true
}

unsafe extern "C" fn gui_set_transient(
    _plugin: *const clap_plugin,
    _window: *const clap_window,
) -> bool {
    false
}

unsafe extern "C" fn gui_suggest_title(_plugin: *const clap_plugin, _title: *const c_char) {}

unsafe extern "C" fn gui_show(plugin: *const clap_plugin) -> bool {
    // SAFETY: as above.
    let gui = lock(&unsafe { this(plugin) }.gui);
    gui.created && gui.parent != 0
}

unsafe extern "C" fn gui_hide(plugin: *const clap_plugin) -> bool {
    // SAFETY: as above.
    lock(&unsafe { this(plugin) }.gui).created
}

// ---------------------------------------------------------------------------------------------
// Factory and entry
// ---------------------------------------------------------------------------------------------

static FACTORY: clap_plugin_factory = clap_plugin_factory {
    get_plugin_count: Some(factory_count),
    get_plugin_descriptor: Some(factory_descriptor),
    create_plugin: Some(factory_create),
};

unsafe extern "C" fn factory_count(_factory: *const clap_plugin_factory) -> u32 {
    fault_at("list");
    PLUGINS.len() as u32
}

unsafe extern "C" fn factory_descriptor(
    _factory: *const clap_plugin_factory,
    index: u32,
) -> *const clap_plugin_descriptor {
    PLUGINS
        .get(index as usize)
        .map_or(core::ptr::null(), |(d, _)| core::ptr::from_ref(*d))
}

unsafe extern "C" fn factory_create(
    _factory: *const clap_plugin_factory,
    host: *const clap_host,
    plugin_id: *const c_char,
) -> *const clap_plugin {
    if host.is_null() || plugin_id.is_null() {
        return core::ptr::null();
    }
    // SAFETY: the host passes a NUL-terminated id.
    let id = unsafe { CStr::from_ptr(plugin_id) };
    let Some(&(desc, kind)) = PLUGINS.iter().find(|(d, _)| {
        // SAFETY: descriptor ids are static C strings.
        let candidate = unsafe { CStr::from_ptr(d.id) };
        candidate == id
    }) else {
        return core::ptr::null();
    };
    let params: &'static [ParamDef] = match kind {
        Kind::Gain => &GAIN_PARAMS,
        Kind::Inspector | Kind::InspectorMidi => &INSPECTOR_PARAMS,
        Kind::Crash | Kind::MultiOut | Kind::Sidechain => &[],
    };
    let plugin = Box::new(Plugin {
        raw: clap_plugin {
            desc: core::ptr::from_ref(desc),
            plugin_data: core::ptr::null_mut(),
            init: Some(plugin_init),
            destroy: Some(plugin_destroy),
            activate: Some(plugin_activate),
            deactivate: Some(plugin_deactivate),
            start_processing: Some(plugin_start_processing),
            stop_processing: Some(plugin_stop_processing),
            reset: Some(plugin_reset),
            process: Some(plugin_process),
            get_extension: Some(plugin_get_extension),
            on_main_thread: Some(plugin_on_main_thread),
        },
        host,
        kind,
        params,
        values: params
            .iter()
            .map(|p| AtomicU64::new(p.default.to_bits()))
            .collect(),
        active: AtomicBool::new(false),
        latency: AtomicU32::new(0),
        pending_latency: AtomicU32::new(0),
        ticks: AtomicU32::new(0),
        timer: AtomicU32::new(CLAP_INVALID_ID),
        #[cfg(target_os = "linux")]
        pipe: Mutex::new(None),
        render_mode: AtomicU32::new(0),
        resets: AtomicU32::new(0),
        renamed: std::sync::atomic::AtomicBool::new(false),
        gui: Mutex::new(Gui::default()),
        audio: UnsafeCell::new(Audio::default()),
        ara_bindings: Mutex::new(Vec::new()),
    });
    let raw = Box::into_raw(plugin);
    // SAFETY: `raw` is the live allocation just leaked; destroyed by `plugin_destroy`.
    unsafe {
        (*raw).raw.plugin_data = raw.cast();
        &raw const (*raw).raw
    }
}

/// Path of this module, from `clap_entry.init`.
static MODULE_PATH: OnceLock<PathBuf> = OnceLock::new();

unsafe extern "C" fn entry_init(plugin_path: *const c_char) -> bool {
    if !plugin_path.is_null() {
        // SAFETY: the host passes a NUL-terminated path.
        let path = unsafe { CStr::from_ptr(plugin_path) };
        let _ = MODULE_PATH.set(PathBuf::from(path.to_string_lossy().into_owned()));
    }
    true
}

// ---------------------------------------------------------------------------------------------
// Presets: discovery factory and the Gain plugin's preset-load extension
// ---------------------------------------------------------------------------------------------

static PRESET_LOAD: clap_plugin_preset_load = clap_plugin_preset_load {
    from_location: Some(preset_from_location),
};

/// Gain value of a preset file (`gain <value>`).
fn file_gain(path: &CStr) -> Option<f64> {
    let text = std::fs::read_to_string(path.to_str().ok()?).ok()?;
    text.trim().strip_prefix("gain ")?.trim().parse().ok()
}

unsafe extern "C" fn preset_from_location(
    plugin: *const clap_plugin,
    kind: clap_preset_discovery_location_kind,
    location: *const c_char,
    load_key: *const c_char,
) -> bool {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    // SAFETY: NUL-terminated strings or null from the host.
    let (location_str, key) = unsafe {
        (
            (!location.is_null()).then(|| CStr::from_ptr(location)),
            (!load_key.is_null()).then(|| CStr::from_ptr(load_key)),
        )
    };
    let gain = match kind {
        CLAP_PRESET_DISCOVERY_LOCATION_PLUGIN => FACTORY_PRESETS
            .iter()
            .find(|(_, k, id, _)| Some(*k) == key && *id == c"com.hyperiondaw.test.gain")
            .map(|(_, _, _, gain)| *gain),
        CLAP_PRESET_DISCOVERY_LOCATION_FILE => location_str.and_then(file_gain),
        _ => None,
    };
    let preset_load = p.host_ext::<clap_host_preset_load>(CLAP_EXT_PRESET_LOAD);
    let Some(gain) = gain else {
        if let Some(f) = preset_load.and_then(|e| e.on_error) {
            // SAFETY: valid host (main thread); the strings outlive the call.
            unsafe {
                f(
                    p.host,
                    kind,
                    location,
                    load_key,
                    0,
                    c"no such preset".as_ptr(),
                )
            };
        }
        return false;
    };
    p.set(GAIN, gain);
    if let Some(rescan) = p
        .host_ext::<clap_host_params>(CLAP_EXT_PARAMS)
        .and_then(|e| e.rescan)
    {
        // SAFETY: valid host (main thread).
        unsafe { rescan(p.host, CLAP_PARAM_RESCAN_VALUES) };
    }
    if let Some(f) = preset_load.and_then(|e| e.loaded) {
        // SAFETY: as above.
        unsafe { f(p.host, kind, location, load_key) };
    }
    true
}

static PROVIDER_DESC: clap_preset_discovery_provider_descriptor =
    clap_preset_discovery_provider_descriptor {
        clap_version: CLAP_VERSION,
        id: c"com.hyperiondaw.test.presets".as_ptr(),
        name: c"HyperION Test Presets".as_ptr(),
        vendor: c"HyperION Test".as_ptr(),
    };

static PRESET_FACTORY: clap_preset_discovery_factory = clap_preset_discovery_factory {
    count: Some(preset_factory_count),
    get_descriptor: Some(preset_factory_descriptor),
    create: Some(preset_factory_create),
};

unsafe extern "C" fn preset_factory_count(_factory: *const clap_preset_discovery_factory) -> u32 {
    1
}

unsafe extern "C" fn preset_factory_descriptor(
    _factory: *const clap_preset_discovery_factory,
    index: u32,
) -> *const clap_preset_discovery_provider_descriptor {
    if index == 0 {
        &raw const PROVIDER_DESC
    } else {
        core::ptr::null()
    }
}

/// One provider object.
struct Provider {
    raw: clap_preset_discovery_provider,
    indexer: *const clap_preset_discovery_indexer,
}

unsafe extern "C" fn preset_factory_create(
    _factory: *const clap_preset_discovery_factory,
    indexer: *const clap_preset_discovery_indexer,
    provider_id: *const c_char,
) -> *const clap_preset_discovery_provider {
    if provider_id.is_null() {
        return core::ptr::null();
    }
    // SAFETY: non-null, and the host passes a NUL-terminated id.
    if unsafe { CStr::from_ptr(provider_id) } != c"com.hyperiondaw.test.presets" {
        return core::ptr::null();
    }
    let provider = Box::into_raw(Box::new(Provider {
        raw: clap_preset_discovery_provider {
            desc: &raw const PROVIDER_DESC,
            provider_data: core::ptr::null_mut(),
            init: Some(provider_init),
            destroy: Some(provider_destroy),
            get_metadata: Some(provider_get_metadata),
            get_extension: Some(provider_get_extension),
        },
        indexer,
    }));
    // SAFETY: just allocated; `raw` is the first field, so the provider pointer is the object.
    unsafe {
        (*provider).raw.provider_data = provider.cast();
        &raw const (*provider).raw
    }
}

/// # Safety
/// `provider` must come from `preset_factory_create` and not be destroyed yet.
unsafe fn provider_of<'a>(provider: *const clap_preset_discovery_provider) -> &'a Provider {
    // SAFETY: per the contract.
    unsafe { &*(*provider).provider_data.cast::<Provider>() }
}

unsafe extern "C" fn provider_init(provider: *const clap_preset_discovery_provider) -> bool {
    // SAFETY: as above; the indexer outlives the provider.
    let indexer = unsafe { &*provider_of(provider).indexer };
    let filetype = clap_preset_discovery_filetype {
        name: c"HyperION test preset".as_ptr(),
        description: core::ptr::null(),
        file_extension: PRESET_EXTENSION.as_ptr(),
    };
    let factory = clap_preset_discovery_location {
        flags: CLAP_PRESET_DISCOVERY_IS_FACTORY_CONTENT,
        name: c"Factory".as_ptr(),
        kind: CLAP_PRESET_DISCOVERY_LOCATION_PLUGIN,
        location: core::ptr::null(),
    };
    let dir = MODULE_PATH
        .get()
        .and_then(|m| m.parent())
        .map(|d| d.join(PRESET_DIR))
        .and_then(|d| CString::new(d.to_string_lossy().into_owned()).ok());
    // SAFETY: valid indexer callbacks; the structs outlive the calls.
    unsafe {
        if let Some(f) = indexer.declare_filetype {
            f(indexer, &raw const filetype);
        }
        if let Some(f) = indexer.declare_location {
            f(indexer, &raw const factory);
            if let Some(dir) = &dir {
                let files = clap_preset_discovery_location {
                    flags: CLAP_PRESET_DISCOVERY_IS_USER_CONTENT,
                    name: c"User".as_ptr(),
                    kind: CLAP_PRESET_DISCOVERY_LOCATION_FILE,
                    location: dir.as_ptr(),
                };
                f(indexer, &raw const files);
            }
        }
    }
    true
}

unsafe extern "C" fn provider_destroy(provider: *const clap_preset_discovery_provider) {
    // SAFETY: the object allocated by `preset_factory_create`, destroyed once.
    drop(unsafe { Box::from_raw((*provider).provider_data.cast::<Provider>()) });
}

unsafe extern "C" fn provider_get_metadata(
    _provider: *const clap_preset_discovery_provider,
    kind: clap_preset_discovery_location_kind,
    location: *const c_char,
    receiver: *const clap_preset_discovery_metadata_receiver,
) -> bool {
    // SAFETY: a valid receiver for the duration of the call.
    let r = unsafe { &*receiver };
    let (Some(begin), Some(add_id)) = (r.begin_preset, r.add_plugin_id) else {
        return false;
    };
    let add = |name: &CStr, key: Option<&CStr>, plugin: &CStr| {
        let id = clap_universal_plugin_id {
            abi: c"clap".as_ptr(),
            id: plugin.as_ptr(),
        };
        // SAFETY: valid receiver callbacks; the strings outlive the calls.
        unsafe {
            if begin(
                receiver,
                name.as_ptr(),
                key.map_or(core::ptr::null(), CStr::as_ptr),
            ) {
                add_id(receiver, &raw const id);
            }
        }
    };
    match kind {
        CLAP_PRESET_DISCOVERY_LOCATION_PLUGIN => {
            for (name, key, plugin, _) in FACTORY_PRESETS {
                add(name, Some(key), plugin);
            }
            true
        }
        CLAP_PRESET_DISCOVERY_LOCATION_FILE if !location.is_null() => {
            // SAFETY: a NUL-terminated path from the host.
            let path = unsafe { CStr::from_ptr(location) };
            if file_gain(path).is_none() {
                return false;
            }
            let stem = path
                .to_str()
                .ok()
                .and_then(|p| std::path::Path::new(p).file_stem()?.to_str())
                .and_then(|s| CString::new(s).ok());
            let Some(stem) = stem else { return false };
            add(&stem, None, c"com.hyperiondaw.test.gain");
            true
        }
        _ => false,
    }
}

unsafe extern "C" fn provider_get_extension(
    _provider: *const clap_preset_discovery_provider,
    _id: *const c_char,
) -> *const c_void {
    core::ptr::null()
}

/// Faults when `HYPERION_TEST_CLAP_FAULT` names `point` (host crash-shield tests): `deinit`
/// (the module's `deinit`) or `list` (the factory's plug-in count).
fn fault_at(point: &str) {
    if std::env::var("HYPERION_TEST_CLAP_FAULT").is_ok_and(|v| v == point) {
        crash();
    }
}

unsafe extern "C" fn entry_deinit() {
    fault_at("deinit");
}

// ---------------------------------------------------------------------------------------------
// ARA factory (`org.ara-audio.ara.factory/2`, public ARA SDK `ARACLAP.h`): one record for the
// gain plug-in, read by the host's ARA discovery, with the shared fixture document controller
// (`common/ara_fixture.rs`). Gain also offers the ARA plug-in extension
// (`org.ara-audio.ara.pluginextension/2`) that binds an instance to a document with roles.
// ---------------------------------------------------------------------------------------------

/// Notes (`kARAContentTypeNotes`).
static ARA_CONTENT: [i32; 1] = [10];

static ARA_FACTORY: ara::Shared<ara::AraFactory> = ara::Shared(ara::AraFactory {
    struct_size: size_of::<ara::AraFactory>(),
    lowest_supported_api_generation: 4,  // 2.0 final
    highest_supported_api_generation: 5, // 2.1
    factory_id: c"org.hyperion.test.clap.ara".as_ptr(),
    initialize_ara_with_configuration: Some(ara::initialize_ara),
    uninitialize_ara: Some(ara::uninitialize_ara),
    plug_in_name: c"HyperION Test CLAP ARA".as_ptr(),
    manufacturer_name: c"HyperION Test".as_ptr(),
    information_url: c"https://example.invalid/clap-ara".as_ptr(),
    version: c"1.0.0".as_ptr(),
    create_document_controller_with_document: Some(ara::create_document_controller),
    document_archive_id: c"org.hyperion.test.clap.ara.archive".as_ptr(),
    compatible_document_archive_ids_count: 0,
    compatible_document_archive_ids: core::ptr::null(),
    analyzeable_content_types_count: 1,
    analyzeable_content_types: ARA_CONTENT.as_ptr(),
    supported_playback_transformation_flags: 0,
    supports_storing_audio_file_chunks: 1,
});

/// `clap_ara_plugin_extension_t` (ARACLAP.h).
#[repr(C)]
struct AraPluginExtension {
    get_factory: unsafe extern "C" fn(*const clap_plugin) -> *const ara::AraFactory,
    bind_to_document_controller: unsafe extern "C" fn(
        *const clap_plugin,
        ara::Ref,
        i32,
        i32,
    ) -> *const ara::ExtensionInstance,
}

unsafe extern "C" fn ara_ext_factory(_: *const clap_plugin) -> *const ara::AraFactory {
    &raw const ARA_FACTORY.0
}

unsafe extern "C" fn ara_ext_bind(
    plugin: *const clap_plugin,
    controller: ara::Ref,
    known: i32,
    assigned: i32,
) -> *const ara::ExtensionInstance {
    // SAFETY: the host calls with a live instance of this module.
    let p = unsafe { this(plugin) };
    if p.active.load(Ordering::Acquire) {
        ara::fixture_assert("bind: the plug-in is active");
    }
    let Some(b) = ara::bind_instance(controller, known, assigned) else {
        return core::ptr::null();
    };
    let out = b.instance();
    lock(&p.ara_bindings).push(b);
    out
}

static ARA_EXTENSION: AraPluginExtension = AraPluginExtension {
    get_factory: ara_ext_factory,
    bind_to_document_controller: ara_ext_bind,
};

/// `clap_ara_factory_t`.
#[repr(C)]
struct ClapAraFactoryTable {
    get_factory_count: unsafe extern "C" fn(*const ClapAraFactoryTable) -> u32,
    get_ara_factory:
        unsafe extern "C" fn(*const ClapAraFactoryTable, u32) -> *const ara::AraFactory,
    get_plugin_id: unsafe extern "C" fn(*const ClapAraFactoryTable, u32) -> *const c_char,
}

unsafe extern "C" fn ara_factory_count(_: *const ClapAraFactoryTable) -> u32 {
    1
}

unsafe extern "C" fn ara_factory_at(
    _: *const ClapAraFactoryTable,
    index: u32,
) -> *const ara::AraFactory {
    if index == 0 {
        &raw const ARA_FACTORY.0
    } else {
        core::ptr::null()
    }
}

unsafe extern "C" fn ara_plugin_id_at(_: *const ClapAraFactoryTable, index: u32) -> *const c_char {
    if index == 0 {
        c"com.hyperiondaw.test.gain".as_ptr()
    } else {
        core::ptr::null()
    }
}

static ARA_TABLE: ClapAraFactoryTable = ClapAraFactoryTable {
    get_factory_count: ara_factory_count,
    get_ara_factory: ara_factory_at,
    get_plugin_id: ara_plugin_id_at,
};

unsafe extern "C" fn entry_get_factory(factory_id: *const c_char) -> *const c_void {
    if factory_id.is_null() {
        return core::ptr::null();
    }
    // SAFETY: the host passes a NUL-terminated id.
    let id = unsafe { CStr::from_ptr(factory_id) };
    if id == CLAP_PLUGIN_FACTORY_ID {
        (&raw const FACTORY).cast()
    } else if id == CLAP_PRESET_DISCOVERY_FACTORY_ID {
        (&raw const PRESET_FACTORY).cast()
    } else if id == c"org.ara-audio.ara.factory/2" {
        (&raw const ARA_TABLE).cast()
    } else {
        core::ptr::null()
    }
}

/// The CLAP module entry point.
#[allow(non_upper_case_globals, reason = "symbol name fixed by the CLAP ABI")]
#[unsafe(no_mangle)]
pub static clap_entry: clap_plugin_entry = clap_plugin_entry {
    clap_version: CLAP_VERSION,
    init: Some(entry_init),
    deinit: Some(entry_deinit),
    get_factory: Some(entry_get_factory),
};
