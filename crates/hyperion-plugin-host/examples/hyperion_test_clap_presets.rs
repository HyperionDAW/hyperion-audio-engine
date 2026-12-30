//! CLAP test instrument whose presets behave like installed ones do: two sound, one is silent,
//! one never finishes loading, one ends the process at its first note and one asks something in
//! a window of its own and waits for the answer. For the generator sound measurement tests
//! (`tests/it/generator_measure.rs`). Written against the raw CLAP C ABI (`clap-sys`); built as
//! a `cdylib` by `cargo test -p hyperion-plugin-host`; never shipped.
#![allow(
    clippy::cast_possible_truncation,
    reason = "test fixture: sample values and small counts"
)]

use std::cell::UnsafeCell;
use std::f64::consts::TAU;
use std::ffi::{CStr, c_char, c_void};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use clap_sys::entry::clap_plugin_entry;
use clap_sys::events::{
    CLAP_CORE_EVENT_SPACE_ID, CLAP_EVENT_MIDI, CLAP_EVENT_NOTE_OFF, CLAP_EVENT_NOTE_ON,
    clap_event_midi, clap_event_note,
};
use clap_sys::ext::audio_ports::{
    CLAP_AUDIO_PORT_IS_MAIN, CLAP_EXT_AUDIO_PORTS, CLAP_PORT_STEREO, clap_audio_port_info,
    clap_plugin_audio_ports,
};
use clap_sys::ext::note_ports::{
    CLAP_EXT_NOTE_PORTS, CLAP_NOTE_DIALECT_CLAP, CLAP_NOTE_DIALECT_MIDI, clap_note_port_info,
    clap_plugin_note_ports,
};
use clap_sys::ext::preset_load::{
    CLAP_EXT_PRESET_LOAD, clap_host_preset_load, clap_plugin_preset_load,
};
use clap_sys::factory::plugin_factory::{CLAP_PLUGIN_FACTORY_ID, clap_plugin_factory};
use clap_sys::factory::preset_discovery::{
    CLAP_PRESET_DISCOVERY_FACTORY_ID, CLAP_PRESET_DISCOVERY_IS_FACTORY_CONTENT,
    CLAP_PRESET_DISCOVERY_LOCATION_PLUGIN, clap_preset_discovery_factory,
    clap_preset_discovery_indexer, clap_preset_discovery_location,
    clap_preset_discovery_location_kind, clap_preset_discovery_metadata_receiver,
    clap_preset_discovery_provider, clap_preset_discovery_provider_descriptor,
};
use clap_sys::host::clap_host;
use clap_sys::id::CLAP_INVALID_ID;
use clap_sys::plugin::{clap_plugin, clap_plugin_descriptor};
use clap_sys::process::{
    CLAP_PROCESS_CONTINUE, CLAP_PROCESS_ERROR, clap_process, clap_process_status,
};
use clap_sys::universal_plugin_id::clap_universal_plugin_id;
use clap_sys::version::CLAP_VERSION;

const PLUGIN_ID: &CStr = c"com.hyperiondaw.test.presets-instrument";
const PROVIDER_ID: &CStr = c"com.hyperiondaw.test.presets-instrument.factory";

/// Presets: name and load key. The names of the first six say a role, so the generator
/// catalogues them.
const PRESETS: [(&CStr, &CStr); 8] = [
    (c"Good Lead", c"good"),
    (c"Silent Pad", c"silent"),
    (c"Hanging Bass", c"hang"),
    (c"Broken Keys", c"crash"),
    (c"Asking Pad", c"window"),
    (c"Short Bass", c"short"),
    (c"Zeta Nine", c"nameless"),
    (c"Rock Kit", c"kit"),
];
const GOOD: usize = 0;
const SILENT: usize = 1;
const HANG: usize = 2;
const CRASH: usize = 3;
const WINDOW: usize = 4;
const SHORT: usize = 5;
// The others sound like `GOOD`.

// ---------------------------------------------------------------------------------------------
// Plugin object
// ---------------------------------------------------------------------------------------------

#[repr(transparent)]
struct Features([*const c_char; 3]);

// SAFETY: the pointers refer to static C strings and are never written.
unsafe impl Sync for Features {}

static FEATURES: Features = Features([
    c"instrument".as_ptr(),
    c"synthesizer".as_ptr(),
    core::ptr::null(),
]);

static DESCRIPTOR: clap_plugin_descriptor = clap_plugin_descriptor {
    clap_version: CLAP_VERSION,
    id: PLUGIN_ID.as_ptr(),
    name: c"HyperION Test CLAP Presets".as_ptr(),
    vendor: c"HyperION Test".as_ptr(),
    url: c"".as_ptr(),
    manual_url: c"".as_ptr(),
    support_url: c"".as_ptr(),
    version: c"1.0.0".as_ptr(),
    description: c"Presets that sound, stay silent, hang, crash or ask".as_ptr(),
    features: FEATURES.0.as_ptr(),
};

/// The one voice.
#[derive(Default)]
struct Voice {
    key: Option<i16>,
    phase: f64,
    level: f64,
    released: bool,
}

struct Plugin {
    raw: clap_plugin,
    host: *const clap_host,
    preset: AtomicUsize,
    rate: UnsafeCell<f64>,
    voice: UnsafeCell<Voice>,
}

/// # Safety
/// `plugin` must come from `factory_create` and not be destroyed yet.
unsafe fn this<'a>(plugin: *const clap_plugin) -> &'a Plugin {
    // SAFETY: per the contract.
    unsafe { &*(*plugin).plugin_data.cast::<Plugin>() }
}

unsafe extern "C" fn plugin_init(_plugin: *const clap_plugin) -> bool {
    true
}

unsafe extern "C" fn plugin_destroy(plugin: *const clap_plugin) {
    // SAFETY: the object allocated by `factory_create`, destroyed once.
    drop(unsafe { Box::from_raw((*plugin).plugin_data.cast::<Plugin>()) });
}

unsafe extern "C" fn plugin_activate(
    plugin: *const clap_plugin,
    sample_rate: f64,
    _min_frames: u32,
    _max_frames: u32,
) -> bool {
    // SAFETY: as above; the plug-in is not processing while it is activated.
    unsafe { *this(plugin).rate.get() = sample_rate };
    true
}

unsafe extern "C" fn plugin_deactivate(_plugin: *const clap_plugin) {}

unsafe extern "C" fn plugin_start_processing(_plugin: *const clap_plugin) -> bool {
    true
}

unsafe extern "C" fn plugin_stop_processing(_plugin: *const clap_plugin) {}

unsafe extern "C" fn plugin_reset(plugin: *const clap_plugin) {
    // SAFETY: as above; called on the audio thread or while it is idle.
    unsafe { *this(plugin).voice.get() = Voice::default() };
}

unsafe extern "C" fn plugin_on_main_thread(_plugin: *const clap_plugin) {}

unsafe extern "C" fn plugin_process(
    plugin: *const clap_plugin,
    process: *const clap_process,
) -> clap_process_status {
    // SAFETY: the host passes a live plug-in and a valid block, on the audio thread, which
    // alone uses `voice` and `rate` now.
    let (p, block, voice, rate) = unsafe {
        let p = this(plugin);
        (p, &*process, &mut *p.voice.get(), *p.rate.get())
    };
    let preset = p.preset.load(Ordering::Relaxed);
    if !block.in_events.is_null() {
        // SAFETY: a valid event list for the duration of the block.
        unsafe { read_events(block.in_events, preset, voice) };
    }
    if block.audio_outputs_count == 0 {
        return CLAP_PROCESS_ERROR;
    }
    // SAFETY: at least one output port with `channel_count` channel pointers.
    let port = unsafe { &*block.audio_outputs };
    if port.data32.is_null() || port.channel_count < 2 {
        return CLAP_PROCESS_ERROR;
    }
    let frames = block.frames_count as usize;
    // SAFETY: two separate channels of `frames` samples each.
    let (left, right) = unsafe {
        (
            std::slice::from_raw_parts_mut(*port.data32, frames),
            std::slice::from_raw_parts_mut(*port.data32.add(1), frames),
        )
    };
    let fall = |seconds: f64| (-1.0 / (seconds * rate)).exp();
    let (held, released) = if preset == SHORT {
        (fall(0.05), fall(0.02))
    } else {
        (1.0, fall(0.05))
    };
    for (l, r) in left.iter_mut().zip(right) {
        let mut value = 0.0;
        if let Some(key) = voice.key
            && preset != SILENT
        {
            value = 0.5 * voice.level * voice.phase.sin();
            let pitch = 440.0 * ((f64::from(key) - 69.0) / 12.0).exp2();
            voice.phase = (voice.phase + TAU * pitch / rate) % TAU;
            voice.level *= if voice.released { released } else { held };
        }
        *l = value as f32;
        // The short preset is wide: its channels are opposite.
        *r = if preset == SHORT { -value } else { value } as f32;
    }
    CLAP_PROCESS_CONTINUE
}

/// Applies the block's events at its start (the host sends notes at frame 0 here).
///
/// # Safety
/// `events` must be a valid event list.
unsafe fn read_events(
    events: *const clap_sys::events::clap_input_events,
    preset: usize,
    voice: &mut Voice,
) {
    // SAFETY: per the contract.
    let list = unsafe { &*events };
    let (Some(size), Some(get)) = (list.size, list.get) else {
        return;
    };
    // SAFETY: as above.
    for i in 0..unsafe { size(events) } {
        // SAFETY: `i` is below the list's size.
        let Some(header) = (unsafe { get(events, i).as_ref() }) else {
            continue;
        };
        if header.space_id != CLAP_CORE_EVENT_SPACE_ID {
            continue;
        }
        let event = core::ptr::from_ref(header);
        match header.type_ {
            CLAP_EVENT_NOTE_ON => {
                if preset == CRASH {
                    std::process::abort();
                }
                // SAFETY: the type says what the event is.
                let note = unsafe { &*event.cast::<clap_event_note>() };
                *voice = Voice {
                    key: Some(note.key),
                    phase: 0.0,
                    level: note.velocity,
                    released: false,
                };
            }
            CLAP_EVENT_NOTE_OFF => voice.released = true,
            CLAP_EVENT_MIDI => {
                // SAFETY: the type says what the event is.
                let midi = unsafe { &*event.cast::<clap_event_midi>() };
                if midi.data[0] & 0xF0 == 0xB0 && midi.data[1] == 120 {
                    *voice = Voice::default();
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Extensions
// ---------------------------------------------------------------------------------------------

static AUDIO_PORTS: clap_plugin_audio_ports = clap_plugin_audio_ports {
    count: Some(audio_ports_count),
    get: Some(audio_ports_get),
};

unsafe extern "C" fn audio_ports_count(_plugin: *const clap_plugin, is_input: bool) -> u32 {
    u32::from(!is_input)
}

unsafe extern "C" fn audio_ports_get(
    _plugin: *const clap_plugin,
    index: u32,
    is_input: bool,
    info: *mut clap_audio_port_info,
) -> bool {
    // SAFETY: a valid out pointer or null.
    let Some(info) = (unsafe { info.as_mut() }) else {
        return false;
    };
    if is_input || index != 0 {
        return false;
    }
    info.id = 1;
    info.name[0] = 0;
    info.flags = CLAP_AUDIO_PORT_IS_MAIN;
    info.channel_count = 2;
    info.port_type = CLAP_PORT_STEREO.as_ptr();
    info.in_place_pair = CLAP_INVALID_ID;
    true
}

static NOTE_PORTS: clap_plugin_note_ports = clap_plugin_note_ports {
    count: Some(note_ports_count),
    get: Some(note_ports_get),
};

unsafe extern "C" fn note_ports_count(_plugin: *const clap_plugin, is_input: bool) -> u32 {
    u32::from(is_input)
}

unsafe extern "C" fn note_ports_get(
    _plugin: *const clap_plugin,
    index: u32,
    is_input: bool,
    info: *mut clap_note_port_info,
) -> bool {
    // SAFETY: a valid out pointer or null.
    let Some(info) = (unsafe { info.as_mut() }) else {
        return false;
    };
    if !is_input || index != 0 {
        return false;
    }
    info.id = 0;
    info.name[0] = 0;
    info.supported_dialects = CLAP_NOTE_DIALECT_CLAP | CLAP_NOTE_DIALECT_MIDI;
    info.preferred_dialect = CLAP_NOTE_DIALECT_CLAP;
    true
}

static PRESET_LOAD: clap_plugin_preset_load = clap_plugin_preset_load {
    from_location: Some(preset_from_location),
};

unsafe extern "C" fn preset_from_location(
    plugin: *const clap_plugin,
    kind: clap_preset_discovery_location_kind,
    location: *const c_char,
    load_key: *const c_char,
) -> bool {
    if load_key.is_null() {
        return false;
    }
    // SAFETY: a live plug-in and a NUL-terminated key.
    let (p, key) = unsafe { (this(plugin), CStr::from_ptr(load_key)) };
    let Some(preset) = PRESETS.iter().position(|(_, k)| *k == key) else {
        return false;
    };
    match preset {
        HANG => loop {
            std::thread::sleep(Duration::from_secs(1));
        },
        WINDOW => ask(),
        _ => {}
    }
    p.preset.store(preset, Ordering::Relaxed);
    // SAFETY: a valid host (main thread); the strings outlive the calls.
    unsafe {
        let Some(get) = (*p.host).get_extension else {
            return true;
        };
        let extension = get(p.host, CLAP_EXT_PRESET_LOAD.as_ptr()).cast::<clap_host_preset_load>();
        if let Some(loaded) = extension.as_ref().and_then(|e| e.loaded) {
            loaded(p.host, kind, location, load_key);
        }
    }
    true
}

/// A question in a window of the plug-in's own that nobody answers.
#[cfg(windows)]
fn ask() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, WS_POPUP, WS_VISIBLE,
    };
    let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
    // SAFETY: a top-level window of the system `STATIC` class, owned by this thread.
    unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP | WS_VISIBLE,
            0,
            0,
            200,
            80,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            core::ptr::null(),
        );
    }
    loop {
        let mut msg = MSG::default();
        // SAFETY: a valid out pointer; this thread's queue.
        while unsafe { PeekMessageW(&raw mut msg, core::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            // SAFETY: a message this thread just took from its queue.
            unsafe { DispatchMessageW(&raw const msg) };
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Without a native window here the question only waits.
#[cfg(not(windows))]
fn ask() {
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

unsafe extern "C" fn plugin_get_extension(
    _plugin: *const clap_plugin,
    id: *const c_char,
) -> *const c_void {
    if id.is_null() {
        return core::ptr::null();
    }
    // SAFETY: the host passes a NUL-terminated id.
    let id = unsafe { CStr::from_ptr(id) };
    if id == CLAP_EXT_AUDIO_PORTS {
        (&raw const AUDIO_PORTS).cast()
    } else if id == CLAP_EXT_NOTE_PORTS {
        (&raw const NOTE_PORTS).cast()
    } else if id == CLAP_EXT_PRESET_LOAD {
        (&raw const PRESET_LOAD).cast()
    } else {
        core::ptr::null()
    }
}

// ---------------------------------------------------------------------------------------------
// Preset discovery
// ---------------------------------------------------------------------------------------------

static PROVIDER_DESC: clap_preset_discovery_provider_descriptor =
    clap_preset_discovery_provider_descriptor {
        clap_version: CLAP_VERSION,
        id: PROVIDER_ID.as_ptr(),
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

unsafe extern "C" fn preset_factory_create(
    _factory: *const clap_preset_discovery_factory,
    indexer: *const clap_preset_discovery_indexer,
    provider_id: *const c_char,
) -> *const clap_preset_discovery_provider {
    // SAFETY: the host passes null or a NUL-terminated id.
    if provider_id.is_null() || unsafe { CStr::from_ptr(provider_id) } != PROVIDER_ID {
        return core::ptr::null();
    }
    Box::into_raw(Box::new(clap_preset_discovery_provider {
        desc: &raw const PROVIDER_DESC,
        provider_data: indexer.cast_mut().cast(),
        init: Some(provider_init),
        destroy: Some(provider_destroy),
        get_metadata: Some(provider_get_metadata),
        get_extension: Some(provider_get_extension),
    }))
}

unsafe extern "C" fn provider_init(provider: *const clap_preset_discovery_provider) -> bool {
    // SAFETY: a live provider, whose data is the host's indexer; that outlives it.
    let indexer = unsafe {
        (*provider)
            .provider_data
            .cast::<clap_preset_discovery_indexer>()
    };
    let factory = clap_preset_discovery_location {
        flags: CLAP_PRESET_DISCOVERY_IS_FACTORY_CONTENT,
        name: c"Factory".as_ptr(),
        kind: CLAP_PRESET_DISCOVERY_LOCATION_PLUGIN,
        location: core::ptr::null(),
    };
    // SAFETY: a valid indexer; the struct outlives the call.
    unsafe {
        (*indexer)
            .declare_location
            .is_some_and(|declare| declare(indexer, &raw const factory))
    }
}

unsafe extern "C" fn provider_destroy(provider: *const clap_preset_discovery_provider) {
    // SAFETY: the object allocated by `preset_factory_create`, destroyed once.
    drop(unsafe { Box::from_raw(provider.cast_mut()) });
}

unsafe extern "C" fn provider_get_metadata(
    _provider: *const clap_preset_discovery_provider,
    kind: clap_preset_discovery_location_kind,
    _location: *const c_char,
    receiver: *const clap_preset_discovery_metadata_receiver,
) -> bool {
    if kind != CLAP_PRESET_DISCOVERY_LOCATION_PLUGIN {
        return false;
    }
    // SAFETY: a valid receiver for the duration of the call.
    let (begin, add_id) = unsafe { ((*receiver).begin_preset, (*receiver).add_plugin_id) };
    let (Some(begin), Some(add_id)) = (begin, add_id) else {
        return false;
    };
    let id = clap_universal_plugin_id {
        abi: c"clap".as_ptr(),
        id: PLUGIN_ID.as_ptr(),
    };
    for (name, key) in PRESETS {
        // SAFETY: valid receiver callbacks; the strings outlive the calls.
        unsafe {
            if begin(receiver, name.as_ptr(), key.as_ptr()) {
                add_id(receiver, &raw const id);
            }
        }
    }
    true
}

unsafe extern "C" fn provider_get_extension(
    _provider: *const clap_preset_discovery_provider,
    _id: *const c_char,
) -> *const c_void {
    core::ptr::null()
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
    1
}

unsafe extern "C" fn factory_descriptor(
    _factory: *const clap_plugin_factory,
    index: u32,
) -> *const clap_plugin_descriptor {
    if index == 0 {
        &raw const DESCRIPTOR
    } else {
        core::ptr::null()
    }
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
    if unsafe { CStr::from_ptr(plugin_id) } != PLUGIN_ID {
        return core::ptr::null();
    }
    let raw = Box::into_raw(Box::new(Plugin {
        raw: clap_plugin {
            desc: &raw const DESCRIPTOR,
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
        preset: AtomicUsize::new(GOOD),
        rate: UnsafeCell::new(44_100.0),
        voice: UnsafeCell::new(Voice::default()),
    }));
    // SAFETY: `raw` is the live allocation just leaked; freed by `plugin_destroy`.
    unsafe {
        (*raw).raw.plugin_data = raw.cast();
        &raw const (*raw).raw
    }
}

unsafe extern "C" fn entry_init(_plugin_path: *const c_char) -> bool {
    true
}

unsafe extern "C" fn entry_deinit() {}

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
