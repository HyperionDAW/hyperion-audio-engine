//! CLAP test plugins whose editor is a real native child window (Win32), for the editor
//! embedding tests (`tests/clap_window.rs`). Written against the raw CLAP C ABI (`clap-sys`); built as a `cdylib` by
//! `cargo test -p hyperion-plugin-host`; never shipped.
//!
//! | Plugin | Editor |
//! | --- | --- |
//! | Window | resizable child window, 400 x 300 logical pixels at scale 1 |
//! | Window Fixed | same window, fixed size |
//!
//! Both are stereo pass-through effects. The editor paints a fixed picture (a background and
//! three blocks placed in proportion to the client area) and records what it
//! receives: the host's GUI calls (`create`, `scale`, `set_parent`, `show`, `hide`, `set_size`,
//! `destroy`) and window messages (`WM_SIZE`, DPI changes, focus, keys, characters, clicks,
//! paints). `clap_plugin_state.save` returns the record as UTF-8 lines; `load` clears it, and
//! a state reading `sleep <ms>` makes the load take that long; `slowgui <ms>` makes the next
//! `gui.set_parent` sleep that long before it creates the window (a slow editor open);
//! `dialoggui <ms>` makes it show a top-level notice window of its own for that long first,
//! pumping its messages (a plug-in's dialog that waits for the user, as a notice about its
//! library); `busy <ms> <save ms>` keeps the main thread busy for `<ms>` right after the
//! load (`clap_host.request_callback`), and then the next save for `<save ms>`.
//! Key `X` (`WM_KEYDOWN`) raises an access violation inside the window procedure, the fault a
//! host's dispatch guard must contain. Key `H` hangs the window procedure for a minute (a hung
//! editor).
//!
//! Sizes follow CLAP on Windows: physical pixels, the logical size times the scale the host set.
//! On other platforms the plugins have no GUI extension.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "test fixture: window sizes are small"
)]
#![cfg_attr(
    not(windows),
    allow(
        dead_code,
        reason = "the native editor window is Win32 only; elsewhere these plug-ins have no editor"
    )
)]

use std::ffi::{CStr, c_char, c_void};
use std::sync::{Mutex, MutexGuard, PoisonError};

use clap_sys::audio_buffer::clap_audio_buffer;
use clap_sys::entry::clap_plugin_entry;
use clap_sys::ext::audio_ports::{
    CLAP_AUDIO_PORT_IS_MAIN, CLAP_EXT_AUDIO_PORTS, CLAP_PORT_STEREO, clap_audio_port_info,
    clap_plugin_audio_ports,
};
use clap_sys::ext::state::{CLAP_EXT_STATE, clap_plugin_state};
use clap_sys::factory::plugin_factory::{CLAP_PLUGIN_FACTORY_ID, clap_plugin_factory};
use clap_sys::host::clap_host;
use clap_sys::id::CLAP_INVALID_ID;
use clap_sys::plugin::{clap_plugin, clap_plugin_descriptor};
use clap_sys::process::{
    CLAP_PROCESS_CONTINUE, CLAP_PROCESS_ERROR, clap_process, clap_process_status,
};
use clap_sys::stream::{clap_istream, clap_ostream};
use clap_sys::version::CLAP_VERSION;

/// Editor size at scale 1 (logical pixels).
const BASE_SIZE: (u32, u32) = (400, 300);
/// Smallest editor size at scale 1 (logical pixels).
const MIN_SIZE: (u32, u32) = (200, 150);
/// The background colour the editor paints (`COLORREF`, 0x00BBGGRR).
const COLOUR: u32 = 0x0060_A040;
/// The picture on the background: `(colour, left, top, right, bottom)` in 1/24 of the client
/// width and height. Asymmetric on purpose, so a flipped, shifted or mis-scaled capture differs
/// from the golden image (`tests/golden/clap_window_editor.png`).
const BLOCKS: [(u32, i32, i32, i32, i32); 3] = [
    (0x0040_3020, 0, 0, 12, 12),
    (0x00E0_E0E0, 0, 20, 24, 24),
    (0x0020_20C0, 18, 6, 21, 12),
];
/// Virtual key that crashes the window procedure.
const CRASH_KEY: usize = b'X' as usize;
/// Virtual key that hangs the window procedure.
const HANG_KEY: usize = b'H' as usize;

// ---------------------------------------------------------------------------------------------
// Descriptors
// ---------------------------------------------------------------------------------------------

#[repr(transparent)]
struct Features<const N: usize>([*const c_char; N]);

// SAFETY: the pointers refer to static C strings and are never written.
unsafe impl<const N: usize> Sync for Features<N> {}

static FEATURES: Features<2> = Features([c"audio-effect".as_ptr(), core::ptr::null()]);

const fn descriptor(id: &'static CStr, name: &'static CStr) -> clap_plugin_descriptor {
    clap_plugin_descriptor {
        clap_version: CLAP_VERSION,
        id: id.as_ptr(),
        name: name.as_ptr(),
        vendor: c"HyperION Test".as_ptr(),
        url: c"".as_ptr(),
        manual_url: c"".as_ptr(),
        support_url: c"".as_ptr(),
        version: c"1.0.0".as_ptr(),
        description: c"Real child-window editor for embedding tests".as_ptr(),
        features: FEATURES.0.as_ptr(),
    }
}

static WINDOW_DESC: clap_plugin_descriptor =
    descriptor(c"com.hyperiondaw.test.window", c"HyperION Test CLAP Window");
static FIXED_DESC: clap_plugin_descriptor = descriptor(
    c"com.hyperiondaw.test.window-fixed",
    c"HyperION Test CLAP Window Fixed",
);

/// Descriptors and whether the editor is resizable.
static PLUGINS: [(&clap_plugin_descriptor, bool); 2] = [(&WINDOW_DESC, true), (&FIXED_DESC, false)];

// ---------------------------------------------------------------------------------------------
// Plugin object
// ---------------------------------------------------------------------------------------------

#[derive(Default, Clone, Copy)]
struct Gui {
    created: bool,
    /// Logical size.
    size: (u32, u32),
    scale: f64,
    /// The editor window (`HWND` as an integer), 0 before `set_parent`.
    window: usize,
}

impl Gui {
    fn physical(&self) -> (u32, u32) {
        let scale = if self.scale > 0.0 { self.scale } else { 1.0 };
        (
            (f64::from(self.size.0) * scale).round() as u32,
            (f64::from(self.size.1) * scale).round() as u32,
        )
    }
}

struct Plugin {
    raw: clap_plugin,
    host: *const clap_host,
    resizable: bool,
    gui: Mutex<Gui>,
    log: Mutex<Vec<String>>,
    /// Milliseconds the next `gui.set_parent` sleeps before it creates the window (a slow
    /// editor open), set by a state reading `slowgui <ms>`.
    gui_delay_ms: std::sync::atomic::AtomicU64,
    /// Milliseconds the next `gui.set_parent` shows a top-level notice window before it
    /// creates the editor, set by a state reading `dialoggui <ms>`.
    gui_dialog_ms: std::sync::atomic::AtomicU64,
    /// Milliseconds the next `on_main_thread` and the next state save sleep, set by a state
    /// reading `busy <ms> <save ms>`.
    main_ms: std::sync::atomic::AtomicU64,
    save_ms: std::sync::atomic::AtomicU64,
}

/// # Safety
/// `plugin` must come from `factory_create` and not be destroyed yet.
unsafe fn this<'a>(plugin: *const clap_plugin) -> &'a Plugin {
    // SAFETY: per the contract `plugin_data` is the leaked `Box<Plugin>` of this instance.
    unsafe { &*(*plugin).plugin_data.cast::<Plugin>() }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Plugin {
    fn record(&self, entry: impl Into<String>) {
        lock(&self.log).push(entry.into());
    }
}

// ---------------------------------------------------------------------------------------------
// clap_plugin
// ---------------------------------------------------------------------------------------------

unsafe extern "C" fn plugin_init(_plugin: *const clap_plugin) -> bool {
    true
}

unsafe extern "C" fn plugin_destroy(plugin: *const clap_plugin) {
    // SAFETY: the host passes a pointer from `factory_create`.
    let p = unsafe { this(plugin) };
    let window = std::mem::take(&mut lock(&p.gui).window);
    win::destroy(window);
    // SAFETY: `plugin_data` is the box leaked by `factory_create`; the host never uses the
    // plugin after `destroy`.
    drop(unsafe { Box::from_raw((*plugin).plugin_data.cast::<Plugin>()) });
}

unsafe extern "C" fn plugin_activate(
    _plugin: *const clap_plugin,
    _sample_rate: f64,
    _min_frames: u32,
    _max_frames: u32,
) -> bool {
    true
}

unsafe extern "C" fn plugin_deactivate(_plugin: *const clap_plugin) {}

unsafe extern "C" fn plugin_start_processing(_plugin: *const clap_plugin) -> bool {
    true
}

unsafe extern "C" fn plugin_stop_processing(_plugin: *const clap_plugin) {}

unsafe extern "C" fn plugin_reset(_plugin: *const clap_plugin) {}

/// Channel `index` of the first buffer of `buffers`, `frames` long.
///
/// # Safety
/// `buffers` must be a valid audio buffer array of `count` entries for the current block.
unsafe fn channel<'a>(
    buffers: *const clap_audio_buffer,
    count: u32,
    index: usize,
    frames: usize,
) -> Option<&'a mut [f32]> {
    if count == 0 || buffers.is_null() {
        return None;
    }
    // SAFETY: per the contract.
    let buffer = unsafe { &*buffers };
    if index >= buffer.channel_count as usize || buffer.data32.is_null() {
        return None;
    }
    // SAFETY: `data32` has `channel_count` entries.
    let data = unsafe { *buffer.data32.add(index) };
    if data.is_null() {
        return None;
    }
    // SAFETY: each channel holds `frames` samples for this block.
    Some(unsafe { std::slice::from_raw_parts_mut(data, frames) })
}

unsafe extern "C" fn plugin_process(
    _plugin: *const clap_plugin,
    process: *const clap_process,
) -> clap_process_status {
    // SAFETY: the host passes a valid block.
    let Some(process) = (unsafe { process.as_ref() }) else {
        return CLAP_PROCESS_ERROR;
    };
    let frames = process.frames_count as usize;
    for ch in 0..2 {
        // SAFETY: valid block; input and output ports are separate buffers.
        let (input, output) = unsafe {
            (
                channel(process.audio_inputs, process.audio_inputs_count, ch, frames),
                channel(
                    process.audio_outputs,
                    process.audio_outputs_count,
                    ch,
                    frames,
                ),
            )
        };
        if let (Some(input), Some(output)) = (input, output) {
            output.copy_from_slice(input);
        }
    }
    CLAP_PROCESS_CONTINUE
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
    } else if id == CLAP_EXT_STATE {
        (&raw const STATE).cast()
    } else {
        win::gui_extension(id)
    }
}

unsafe extern "C" fn plugin_on_main_thread(plugin: *const clap_plugin) {
    // SAFETY: the host passes a pointer from `factory_create`.
    sleep_once(&unsafe { this(plugin) }.main_ms);
}

/// Sleeps the milliseconds in `ms`, once.
fn sleep_once(ms: &std::sync::atomic::AtomicU64) {
    let ms = ms.swap(0, std::sync::atomic::Ordering::Relaxed);
    std::thread::sleep(std::time::Duration::from_millis(ms));
}

// ---------------------------------------------------------------------------------------------
// Audio ports and state
// ---------------------------------------------------------------------------------------------

static AUDIO_PORTS: clap_plugin_audio_ports = clap_plugin_audio_ports {
    count: Some(audio_ports_count),
    get: Some(audio_ports_get),
};

unsafe extern "C" fn audio_ports_count(_plugin: *const clap_plugin, _is_input: bool) -> u32 {
    1
}

unsafe extern "C" fn audio_ports_get(
    _plugin: *const clap_plugin,
    index: u32,
    is_input: bool,
    info: *mut clap_audio_port_info,
) -> bool {
    // SAFETY: the host passes a valid out-pointer or null.
    let Some(info) = (unsafe { info.as_mut() }) else {
        return false;
    };
    if index != 0 {
        return false;
    }
    info.id = u32::from(!is_input);
    let name: &CStr = if is_input { c"Main In" } else { c"Main Out" };
    for (dst, src) in info.name.iter_mut().zip(name.to_bytes_with_nul()) {
        *dst = *src as c_char;
    }
    info.flags = CLAP_AUDIO_PORT_IS_MAIN;
    info.channel_count = 2;
    info.port_type = CLAP_PORT_STEREO.as_ptr();
    info.in_place_pair = CLAP_INVALID_ID;
    true
}

static STATE: clap_plugin_state = clap_plugin_state {
    save: Some(state_save),
    load: Some(state_load),
};

unsafe extern "C" fn state_save(plugin: *const clap_plugin, stream: *const clap_ostream) -> bool {
    // SAFETY: as above.
    let p = unsafe { this(plugin) };
    sleep_once(&p.save_ms);
    let text = lock(&p.log).join("\n");
    // SAFETY: valid stream or null.
    let Some(write) = (unsafe { stream.as_ref() }).and_then(|s| s.write) else {
        return false;
    };
    let mut rest = text.as_bytes();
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
    // SAFETY: as above.
    lock(&unsafe { this(plugin) }.log).clear();
    // A state reading `sleep <ms>` makes the load that slow (a slow request while the editor
    // is open).
    let mut text = [0u8; 32];
    // SAFETY: valid stream or null.
    if let Some(read) = (unsafe { stream.as_ref() }).and_then(|s| s.read) {
        // SAFETY: valid stream; `text` is writable for its length.
        let n = unsafe { read(stream, text.as_mut_ptr().cast(), text.len() as u64) };
        let n = usize::try_from(n).unwrap_or(0).min(text.len());
        if let Some(ms) = std::str::from_utf8(&text[..n])
            .ok()
            .and_then(|t| t.strip_prefix("sleep "))
            .and_then(|ms| ms.trim().parse::<u64>().ok())
        {
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
        if let Some(ms) = std::str::from_utf8(&text[..n])
            .ok()
            .and_then(|t| t.strip_prefix("slowgui "))
            .and_then(|ms| ms.trim().parse::<u64>().ok())
        {
            // SAFETY: as above.
            let p = unsafe { this(plugin) };
            p.gui_delay_ms
                .store(ms, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(ms) = std::str::from_utf8(&text[..n])
            .ok()
            .and_then(|t| t.strip_prefix("dialoggui "))
            .and_then(|ms| ms.trim().parse::<u64>().ok())
        {
            // SAFETY: as above.
            let p = unsafe { this(plugin) };
            p.gui_dialog_ms
                .store(ms, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some((main, save)) = std::str::from_utf8(&text[..n])
            .ok()
            .and_then(|t| t.strip_prefix("busy "))
            .and_then(|ms| ms.trim().split_once(' '))
            .and_then(|(main, save)| Some((main.parse().ok()?, save.parse().ok()?)))
        {
            // SAFETY: as above.
            let p = unsafe { this(plugin) };
            p.main_ms.store(main, std::sync::atomic::Ordering::Relaxed);
            p.save_ms.store(save, std::sync::atomic::Ordering::Relaxed);
            // SAFETY: the host outlives its plug-ins; checked not null at the creation.
            if let Some(request) = unsafe { (*p.host).request_callback } {
                // SAFETY: as above.
                unsafe { request(p.host) };
            }
        }
    }
    true
}

// ---------------------------------------------------------------------------------------------
// GUI (Win32 child window)
// ---------------------------------------------------------------------------------------------

#[cfg(windows)]
mod win {
    use std::ffi::{CStr, c_char, c_void};

    use clap_sys::ext::gui::{
        CLAP_EXT_GUI, CLAP_WINDOW_API_WIN32, clap_gui_resize_hints, clap_plugin_gui, clap_window,
    };
    use clap_sys::plugin::clap_plugin;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, PAINTSTRUCT,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_USERDATA, GetClassInfoExW,
        GetClientRect, GetWindowLongPtrW, RegisterClassExW, SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos, ShowWindow, UnregisterClassW,
        WM_CHAR, WM_DPICHANGED_AFTERPARENT, WM_KEYDOWN, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_NCDESTROY,
        WM_PAINT, WM_SETFOCUS, WM_SIZE, WNDCLASSEXW, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
    };

    use super::{
        BASE_SIZE, BLOCKS, COLOUR, CRASH_KEY, Gui, HANG_KEY, MIN_SIZE, Plugin, lock, this,
    };

    /// Window class name (UTF-16, NUL-terminated).
    const CLASS: &[u16] = &utf16(b"HypTestClapWin ");

    /// Signature of a window procedure.
    type WindowProc = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;

    /// ASCII to UTF-16 at compile time.
    const fn utf16<const N: usize>(ascii: &[u8; N]) -> [u16; N] {
        let mut out = [0u16; N];
        let mut i = 0;
        while i < N {
            out[i] = ascii[i] as u16;
            i += 1;
        }
        out
    }

    /// Registers the window class, or reuses it when it already exists with this module's window
    /// procedure (other instances, other test threads). A class left by an earlier load of the
    /// module at another address (its procedure would dangle) is replaced.
    fn register_class() -> bool {
        // SAFETY: the module handle of the process image; the class is local to it.
        let instance = unsafe { GetModuleHandleW(core::ptr::null()) };
        let ours = window_proc as WindowProc as usize;
        // SAFETY: an all-zero `WNDCLASSEXW` is valid output storage.
        let mut existing: WNDCLASSEXW = unsafe { core::mem::zeroed() };
        existing.cbSize = size_of::<WNDCLASSEXW>() as u32;
        // SAFETY: valid name and out-pointer.
        if unsafe { GetClassInfoExW(instance, CLASS.as_ptr(), &raw mut existing) } != 0 {
            if existing.lpfnWndProc.map(|f| f as usize) == Some(ours) {
                return true;
            }
            // SAFETY: plain Win32 call; no window of a stale class can exist (its module is gone).
            unsafe { UnregisterClassW(CLASS.as_ptr(), instance) };
        }
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: CLASS.as_ptr(),
            // SAFETY: an all-zero `WNDCLASSEXW` is a valid "no extra" value for the rest.
            ..unsafe { core::mem::zeroed() }
        };
        // SAFETY: valid class description with a static name. Another thread may have registered
        // it meanwhile: then it exists with our procedure.
        unsafe {
            RegisterClassExW(&raw const class) != 0
                || GetClassInfoExW(instance, CLASS.as_ptr(), &raw mut existing) != 0
        }
    }

    /// Destroys the editor window `window` (0: none).
    pub(super) fn destroy(window: usize) {
        if window != 0 {
            // SAFETY: a window this module created on the current (main) thread.
            unsafe { DestroyWindow(window as HWND) };
        }
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: GWLP_USERDATA holds the owning plugin (set right after creation, cleared on
        // WM_NCDESTROY); the plugin outlives its window (`gui_destroy` and `plugin_destroy`
        // destroy the window first).
        let plugin = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const Plugin;
        // SAFETY: as above.
        if let Some(p) = unsafe { plugin.as_ref() } {
            let low = (lparam as usize & 0xFFFF) as u32;
            let high = ((lparam as usize >> 16) & 0xFFFF) as u32;
            match message {
                WM_SIZE => p.record(format!("size {low} {high}")),
                WM_DPICHANGED_AFTERPARENT => p.record("dpi changed"),
                WM_SETFOCUS => p.record("focus"),
                WM_KILLFOCUS => p.record("blur"),
                WM_KEYDOWN => {
                    p.record(format!("key 0x{wparam:02X}"));
                    if wparam == CRASH_KEY {
                        crash();
                    }
                    if wparam == HANG_KEY {
                        std::thread::sleep(std::time::Duration::from_secs(60));
                    }
                }
                WM_CHAR => p.record(format!("char 0x{wparam:02X}")),
                WM_LBUTTONDOWN => {
                    p.record("click");
                    // SAFETY: our own window, on its thread.
                    unsafe { SetFocus(hwnd) };
                }
                WM_PAINT => {
                    p.record("paint");
                    paint(hwnd);
                    return 0;
                }
                WM_NCDESTROY => {
                    // SAFETY: our own window.
                    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
                }
                _ => {}
            }
        }
        // SAFETY: default handling of a message of our window.
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }

    /// Fills the client area with [`COLOUR`] and draws [`BLOCKS`] on it. The picture depends
    /// only on the client size (the update region just clips it).
    fn paint(hwnd: HWND) {
        // SAFETY: an all-zero `PAINTSTRUCT` is valid output storage.
        let mut ps: PAINTSTRUCT = unsafe { core::mem::zeroed() };
        let mut client = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: our own window and a valid out-pointer.
        unsafe { GetClientRect(hwnd, &raw mut client) };
        let (w, h) = (client.right, client.bottom);
        let fill = |dc, colour: u32, rect: RECT| {
            // SAFETY: the paint DC of our window; the brush is deleted after use.
            unsafe {
                let brush = CreateSolidBrush(colour);
                FillRect(dc, &raw const rect, brush);
                DeleteObject(brush);
            }
        };
        // SAFETY: WM_PAINT of our own window.
        let dc = unsafe { BeginPaint(hwnd, &raw mut ps) };
        fill(dc, COLOUR, client);
        for (colour, left, top, right, bottom) in BLOCKS {
            let rect = RECT {
                left: w * left / 24,
                top: h * top / 24,
                right: w * right / 24,
                bottom: h * bottom / 24,
            };
            fill(dc, colour, rect);
        }
        // SAFETY: ends the paint started above.
        unsafe { EndPaint(hwnd, &raw const ps) };
    }

    /// Raises an access violation (the deliberate crash of the window procedure).
    fn crash() {
        unsafe extern "system" {
            fn RaiseException(code: u32, flags: u32, count: u32, arguments: *const usize);
        }
        // SAFETY: raising a structured exception is the purpose of the crash key.
        unsafe { RaiseException(0xC000_0005, 0, 0, core::ptr::null()) };
    }

    /// Resizes the editor window to the physical size of `gui`.
    fn apply_size(gui: &Gui) {
        if gui.window == 0 {
            return;
        }
        let (w, h) = gui.physical();
        // SAFETY: our own window, on the main thread.
        unsafe {
            SetWindowPos(
                gui.window as HWND,
                core::ptr::null_mut(),
                0,
                0,
                w as i32,
                h as i32,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    pub(super) fn gui_extension(id: &CStr) -> *const c_void {
        if id == CLAP_EXT_GUI {
            (&raw const GUI).cast()
        } else {
            core::ptr::null()
        }
    }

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

    /// # Safety
    /// `api` must be null or NUL-terminated.
    unsafe fn is_win32(api: *const c_char, floating: bool) -> bool {
        // SAFETY: per the contract.
        !floating && !api.is_null() && unsafe { CStr::from_ptr(api) } == CLAP_WINDOW_API_WIN32
    }

    unsafe extern "C" fn gui_is_api_supported(
        _plugin: *const clap_plugin,
        api: *const c_char,
        floating: bool,
    ) -> bool {
        // SAFETY: the host passes a NUL-terminated api name.
        unsafe { is_win32(api, floating) }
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
            api.write(CLAP_WINDOW_API_WIN32.as_ptr());
            floating.write(false);
        }
        true
    }

    unsafe extern "C" fn gui_create(
        plugin: *const clap_plugin,
        api: *const c_char,
        floating: bool,
    ) -> bool {
        // SAFETY: the host passes a pointer from `factory_create`.
        let p = unsafe { this(plugin) };
        // SAFETY: NUL-terminated api name.
        if !unsafe { is_win32(api, floating) } {
            return false;
        }
        let mut gui = lock(&p.gui);
        if gui.created {
            return false;
        }
        *gui = Gui {
            created: true,
            size: BASE_SIZE,
            scale: 1.0,
            window: 0,
        };
        p.record("create");
        true
    }

    unsafe extern "C" fn gui_destroy(plugin: *const clap_plugin) {
        // SAFETY: as above.
        let p = unsafe { this(plugin) };
        let window = std::mem::take(&mut *lock(&p.gui)).window;
        destroy(window);
        p.record("destroy");
    }

    unsafe extern "C" fn gui_set_scale(plugin: *const clap_plugin, scale: f64) -> bool {
        // SAFETY: as above.
        let p = unsafe { this(plugin) };
        if !(scale.is_finite() && scale > 0.0) {
            return false;
        }
        let mut gui = lock(&p.gui);
        if !gui.created {
            return false;
        }
        p.record(format!("scale {scale}"));
        gui.scale = scale;
        let snapshot = *gui;
        drop(gui);
        apply_size(&snapshot);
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
        let (w, h) = gui.physical();
        // SAFETY: valid out-pointers.
        unsafe {
            width.write(w);
            height.write(h);
        }
        true
    }

    unsafe extern "C" fn gui_can_resize(plugin: *const clap_plugin) -> bool {
        // SAFETY: as above.
        unsafe { this(plugin) }.resizable
    }

    unsafe extern "C" fn gui_get_resize_hints(
        plugin: *const clap_plugin,
        hints: *mut clap_gui_resize_hints,
    ) -> bool {
        // SAFETY: as above.
        let resizable = unsafe { this(plugin) }.resizable;
        if hints.is_null() {
            return false;
        }
        // SAFETY: valid out-pointer.
        unsafe {
            hints.write(clap_gui_resize_hints {
                can_resize_horizontally: resizable,
                can_resize_vertically: resizable,
                preserve_aspect_ratio: false,
                aspect_ratio_width: 0,
                aspect_ratio_height: 0,
            });
        }
        true
    }

    unsafe extern "C" fn gui_adjust_size(
        plugin: *const clap_plugin,
        width: *mut u32,
        height: *mut u32,
    ) -> bool {
        // SAFETY: as above.
        let p = unsafe { this(plugin) };
        if width.is_null() || height.is_null() {
            return false;
        }
        let gui = lock(&p.gui);
        let fixed = gui.physical();
        let scale = if gui.scale > 0.0 { gui.scale } else { 1.0 };
        let min = (
            (f64::from(MIN_SIZE.0) * scale).round() as u32,
            (f64::from(MIN_SIZE.1) * scale).round() as u32,
        );
        // SAFETY: valid in/out pointers.
        unsafe {
            if p.resizable {
                width.write(width.read().max(min.0));
                height.write(height.read().max(min.1));
            } else {
                width.write(fixed.0);
                height.write(fixed.1);
            }
        }
        true
    }

    unsafe extern "C" fn gui_set_size(plugin: *const clap_plugin, width: u32, height: u32) -> bool {
        // SAFETY: as above.
        let p = unsafe { this(plugin) };
        let mut gui = lock(&p.gui);
        if !gui.created {
            return false;
        }
        p.record(format!("set_size {width} {height}"));
        if !p.resizable {
            return (width, height) == gui.physical();
        }
        let scale = if gui.scale > 0.0 { gui.scale } else { 1.0 };
        gui.size = (
            (f64::from(width) / scale).round() as u32,
            (f64::from(height) / scale).round() as u32,
        );
        let snapshot = *gui;
        drop(gui);
        apply_size(&snapshot);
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
        if !unsafe { is_win32(window.api, false) } {
            return false;
        }
        // SAFETY: the Win32 variant of the handle union.
        let parent = unsafe { window.specific.win32 };
        let (w, h) = {
            let gui = lock(&p.gui);
            if !gui.created || gui.window != 0 || parent.is_null() || !register_class() {
                return false;
            }
            gui.physical()
        };
        p.record("set_parent");
        let delay = p.gui_delay_ms.swap(0, std::sync::atomic::Ordering::Relaxed);
        if delay > 0 {
            std::thread::sleep(std::time::Duration::from_millis(delay));
        }
        let dialog = p
            .gui_dialog_ms
            .swap(0, std::sync::atomic::Ordering::Relaxed);
        if dialog > 0 {
            show_notice(std::time::Duration::from_millis(dialog));
        }
        // SAFETY: a child of the host's window, created on the main thread; the class is
        // registered.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                CLASS.as_ptr(),
                core::ptr::null(),
                WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                0,
                0,
                w as i32,
                h as i32,
                parent.cast(),
                core::ptr::null_mut(),
                GetModuleHandleW(core::ptr::null()),
                core::ptr::null(),
            )
        };
        if hwnd.is_null() {
            return false;
        }
        // SAFETY: our new window; the plugin outlives it.
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, core::ptr::from_ref(p) as isize) };
        lock(&p.gui).window = hwnd as usize;
        true
    }

    /// A top-level window of this process, shown for `time` while its messages are pumped (the
    /// modal loop of a plug-in's own notice), then destroyed.
    fn show_notice(time: std::time::Duration) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage, WS_POPUP, WS_VISIBLE,
        };
        let class = utf16::<7>(b"STATIC\0");
        let title = utf16::<7>(b"Notice\0");
        // SAFETY: a top-level window of the system `STATIC` class, owned by this thread.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_POPUP | WS_VISIBLE,
                0,
                0,
                200,
                80,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                GetModuleHandleW(core::ptr::null()),
                core::ptr::null(),
            )
        };
        let start = std::time::Instant::now();
        while start.elapsed() < time {
            // SAFETY: `MSG` is plain data; zero is a valid bit pattern.
            let mut msg: MSG = unsafe { core::mem::zeroed() };
            // SAFETY: valid out-pointer; this thread's queue.
            while unsafe { PeekMessageW(&raw mut msg, core::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0
            {
                // SAFETY: a message this thread just took from its queue.
                unsafe {
                    TranslateMessage(&raw const msg);
                    DispatchMessageW(&raw const msg);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if !hwnd.is_null() {
            // SAFETY: our own window, on its thread.
            unsafe { DestroyWindow(hwnd) };
        }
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
        let p = unsafe { this(plugin) };
        let window = lock(&p.gui).window;
        if window == 0 {
            return false;
        }
        p.record("show");
        // SAFETY: our own window, on the main thread.
        unsafe { ShowWindow(window as HWND, SW_SHOWNA) };
        true
    }

    unsafe extern "C" fn gui_hide(plugin: *const clap_plugin) -> bool {
        // SAFETY: as above.
        let p = unsafe { this(plugin) };
        let window = lock(&p.gui).window;
        if window == 0 {
            return false;
        }
        p.record("hide");
        // SAFETY: our own window, on the main thread.
        unsafe { ShowWindow(window as HWND, SW_HIDE) };
        true
    }
}

#[cfg(not(windows))]
mod win {
    use std::ffi::{CStr, c_void};

    pub(super) fn gui_extension(_id: &CStr) -> *const c_void {
        core::ptr::null()
    }

    pub(super) fn destroy(_window: usize) {}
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
    let Some(&(desc, resizable)) = PLUGINS.iter().find(|(d, _)| {
        // SAFETY: descriptor ids are static C strings.
        let candidate = unsafe { CStr::from_ptr(d.id) };
        candidate == id
    }) else {
        return core::ptr::null();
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
        resizable,
        gui: Mutex::new(Gui::default()),
        log: Mutex::new(Vec::new()),
        gui_delay_ms: std::sync::atomic::AtomicU64::new(0),
        gui_dialog_ms: std::sync::atomic::AtomicU64::new(0),
        main_ms: std::sync::atomic::AtomicU64::new(0),
        save_ms: std::sync::atomic::AtomicU64::new(0),
    });
    let raw = Box::into_raw(plugin);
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
    if unsafe { CStr::from_ptr(factory_id) } == CLAP_PLUGIN_FACTORY_ID {
        (&raw const FACTORY).cast()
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
