//! The plug-in's own X11 UI (`ui:X11UI`): its library is loaded, the UI is created inside the
//! host window (`ui:parent`) and driven by the controller's idle (port values in, port writes
//! out, `ui:idleInterface`). Linux with `lv2-lilv`.
//!
//! The UI gets the URID map, the host window, a resize callback (`ui:resize`), the
//! plug-in's handle (`instance-access`, for UIs that talk to their DSP directly), the display
//! scale (`ui:scaleFactor` in `options:options`), grab and release of controls (`ui:touch`),
//! port indices by symbol (`ui:portMap`) and the announcement that the host calls its idle
//! interface. A UI that never states its size gets the size of its X11 window. Only float
//! control-port writes (protocol 0) are taken; atom messages from the UI are ignored.
//!
//! UI libraries stay loaded once opened: toolkit libraries often register process-wide state
//! that unloading would leave dangling.

use core::cell::Cell;
use core::ffi::{CStr, c_char, c_void};
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use super::Feature;
use super::controller::{UiDriver, UiEdit, UiEdits, UiFactory};
use super::lilv_instance::Core;
use crate::{ParentWindow, PluginEditor, PluginError};

const UI_PARENT: &CStr = c"http://lv2plug.in/ns/extensions/ui#parent";
const UI_RESIZE: &CStr = c"http://lv2plug.in/ns/extensions/ui#resize";
const UI_IDLE: &CStr = c"http://lv2plug.in/ns/extensions/ui#idleInterface";
const INSTANCE_ACCESS: &CStr = c"http://lv2plug.in/ns/ext/instance-access";
const UI_SCALE_FACTOR: &CStr = c"http://lv2plug.in/ns/extensions/ui#scaleFactor";
const UI_TOUCH: &CStr = c"http://lv2plug.in/ns/extensions/ui#touch";
const UI_PORT_MAP: &CStr = c"http://lv2plug.in/ns/extensions/ui#portMap";

/// `LV2UI_INVALID_PORT_INDEX`: the answer of `ui:portMap` for an unknown symbol.
const INVALID_PORT: u32 = u32::MAX;

/// The size a UI that never states one opens with.
const DEFAULT_SIZE: (u32, u32) = (400, 300);

type WriteFn = unsafe extern "C" fn(
    controller: *mut c_void,
    port: u32,
    size: u32,
    protocol: u32,
    buffer: *const c_void,
);

/// `LV2UI_Descriptor`.
#[repr(C)]
struct UiDescriptor {
    uri: *const c_char,
    instantiate: Option<
        unsafe extern "C" fn(
            descriptor: *const UiDescriptor,
            plugin_uri: *const c_char,
            bundle_path: *const c_char,
            write: WriteFn,
            controller: *mut c_void,
            widget: *mut *mut c_void,
            features: *const *const Feature,
        ) -> *mut c_void,
    >,
    cleanup: Option<unsafe extern "C" fn(handle: *mut c_void)>,
    port_event: Option<
        unsafe extern "C" fn(
            handle: *mut c_void,
            port: u32,
            size: u32,
            protocol: u32,
            buffer: *const c_void,
        ),
    >,
    extension_data: Option<unsafe extern "C" fn(uri: *const c_char) -> *const c_void>,
}

type DescriptorFn = unsafe extern "C" fn(index: u32) -> *const UiDescriptor;

/// `LV2UI_Idle_Interface`.
#[repr(C)]
struct IdleInterface {
    idle: Option<unsafe extern "C" fn(handle: *mut c_void) -> i32>,
}

/// `LV2UI_Resize`: offered by the host (the UI asks for a size) and by the UI (the host sets
/// one).
#[repr(C)]
struct Resize {
    handle: *mut c_void,
    ui_resize: Option<unsafe extern "C" fn(handle: *mut c_void, width: i32, height: i32) -> i32>,
}

/// `LV2UI_Touch`: the UI says the user grabbed or released a control.
#[repr(C)]
struct Touch {
    handle: *mut c_void,
    touch: Option<unsafe extern "C" fn(handle: *mut c_void, port: u32, grabbed: bool)>,
}

/// `LV2UI_Port_Map`: the UI looks up a port index by its symbol.
#[repr(C)]
struct PortMap {
    handle: *mut c_void,
    port_index: Option<unsafe extern "C" fn(handle: *mut c_void, symbol: *const c_char) -> u32>,
}

/// Where the plug-in's X11 UI lives, as `lilv` reads it.
#[derive(Debug, Clone)]
pub struct X11UiInfo {
    /// The UI's URI.
    pub uri: String,
    /// The UI's shared library.
    pub binary: PathBuf,
    /// The UI's bundle folder.
    pub bundle: PathBuf,
}

/// Opens the X11 UI of one instance.
pub(crate) struct X11UiFactory {
    core: Arc<Core>,
    plugin_uri: String,
    ui: X11UiInfo,
    /// `(lv2:symbol, port index)` of every port, for `ui:portMap`.
    symbols: Arc<[(String, u32)]>,
}

impl X11UiFactory {
    pub(crate) fn new(
        core: Arc<Core>,
        plugin_uri: String,
        ui: X11UiInfo,
        symbols: Arc<[(String, u32)]>,
    ) -> Self {
        Self {
            core,
            plugin_uri,
            ui,
            symbols,
        }
    }
}

/// What the UI's callbacks reach: kept at a stable address (boxed) for the UI's lifetime.
struct Shared {
    edits: UiEdits,
    /// The size the UI asked for, not yet passed to the host.
    requested: Cell<Option<(u32, u32)>>,
    size: Cell<(u32, u32)>,
    symbols: Arc<[(String, u32)]>,
}

unsafe extern "C" fn write_port(
    controller: *mut c_void,
    port: u32,
    size: u32,
    protocol: u32,
    buffer: *const c_void,
) {
    if controller.is_null() || buffer.is_null() || protocol != 0 || size != 4 {
        return;
    }
    // SAFETY: `controller` is the `Shared` handed to `instantiate`, alive until `cleanup`
    // returned; `buffer` holds one float (protocol 0, size 4).
    let (shared, value) = unsafe {
        (
            &*controller.cast::<Shared>(),
            buffer.cast::<f32>().read_unaligned(),
        )
    };
    if let Ok(mut edits) = shared.edits.try_borrow_mut() {
        edits.push(UiEdit::Value(port, value));
    }
}

unsafe extern "C" fn host_port_index(handle: *mut c_void, symbol: *const c_char) -> u32 {
    if handle.is_null() || symbol.is_null() {
        return INVALID_PORT;
    }
    // SAFETY: `handle` is the `Shared` of this UI, alive until `cleanup` returned; `symbol` is
    // a NUL-terminated string (the feature's contract).
    let (shared, symbol) = unsafe { (&*handle.cast::<Shared>(), CStr::from_ptr(symbol)) };
    let Ok(symbol) = symbol.to_str() else {
        return INVALID_PORT;
    };
    shared
        .symbols
        .iter()
        .find(|(s, _)| s == symbol)
        .map_or(INVALID_PORT, |&(_, index)| index)
}

unsafe extern "C" fn host_touch(handle: *mut c_void, port: u32, grabbed: bool) {
    if handle.is_null() {
        return;
    }
    // SAFETY: `handle` is the `Shared` of this UI, alive until `cleanup` returned.
    let shared = unsafe { &*handle.cast::<Shared>() };
    if let Ok(mut edits) = shared.edits.try_borrow_mut() {
        edits.push(UiEdit::Touch(port, grabbed));
    }
}

unsafe extern "C" fn host_resize(handle: *mut c_void, width: i32, height: i32) -> i32 {
    let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
        return 1;
    };
    if handle.is_null() || width == 0 || height == 0 {
        return 1;
    }
    // SAFETY: `handle` is the `Shared` of this UI, alive until `cleanup` returned.
    let shared = unsafe { &*handle.cast::<Shared>() };
    shared.size.set((width, height));
    shared.requested.set(Some((width, height)));
    0
}

/// `LV2_Options_Option`; a record with key 0 ends the list.
#[repr(C)]
struct UiOption {
    context: u32,
    subject: u32,
    key: u32,
    size: u32,
    kind: u32,
    value: *const c_void,
}

/// The UI's `options:options`: the display scale (`ui:scaleFactor`).
struct UiOptions {
    _scale: Box<f32>,
    records: Box<[UiOption; 2]>,
}

impl UiOptions {
    fn new(scale: f64) -> Self {
        let map = super::urid::process_map();
        #[allow(
            clippy::cast_possible_truncation,
            reason = "ui:scaleFactor is an atom:Float"
        )]
        let scale = Box::new(if scale.is_finite() && scale > 0.0 {
            scale as f32
        } else {
            1.0
        });
        let records = Box::new([
            UiOption {
                context: 0,
                subject: 0,
                key: map.map(UI_SCALE_FACTOR),
                size: 4,
                kind: map.map_str(super::options::ATOM_FLOAT),
                value: core::ptr::from_ref(&*scale).cast(),
            },
            UiOption {
                context: 0,
                subject: 0,
                key: 0,
                size: 0,
                kind: 0,
                value: core::ptr::null(),
            },
        ]);
        Self {
            _scale: scale,
            records,
        }
    }

    fn feature(&self) -> Feature {
        Feature {
            uri: super::options::OPTIONS.as_ptr(),
            data: self.records.as_ptr().cast_mut().cast(),
        }
    }
}

/// The display `window_size` queries on, while its error handler is installed.
static QUERY_DISPLAY: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());
/// The error handler that was installed before `window_size` put its own.
static PREVIOUS_HANDLER: AtomicUsize = AtomicUsize::new(0);

type ErrorHandler = unsafe extern "C" fn(display: *mut c_void, event: *mut c_void) -> i32;

/// Swallows the X errors of `window_size`'s own connection (a dead or foreign window id from
/// the plug-in would otherwise reach Xlib's default handler, which ends the process); errors
/// of other connections go to the handler that was installed before.
unsafe extern "C" fn ignore_query_errors(display: *mut c_void, event: *mut c_void) -> i32 {
    if display == QUERY_DISPLAY.load(Ordering::Acquire) {
        return 0;
    }
    let previous = PREVIOUS_HANDLER.load(Ordering::Acquire);
    if previous == 0 {
        return 0;
    }
    // SAFETY: `previous` is the non-null handler `XSetErrorHandler` returned, stored as an
    // address; handlers stay valid for the process.
    unsafe {
        let previous: ErrorHandler = core::mem::transmute::<usize, ErrorHandler>(previous);
        previous(display, event)
    }
}

/// The size of the X11 window `window` (through `libX11`, loaded at run time), for a UI that
/// never states its size through `ui:resize`. `None` when `libX11` or the display is not
/// there, or the server refuses the window. Runs once per UI open, on the thread that opens
/// editors (the host's UI thread); it opens and closes its own display connection.
fn window_size(window: u64) -> Option<(u32, u32)> {
    type OpenDisplay = unsafe extern "C" fn(name: *const c_char) -> *mut c_void;
    type CloseDisplay = unsafe extern "C" fn(display: *mut c_void) -> i32;
    type SyncFn = unsafe extern "C" fn(display: *mut c_void, discard: i32) -> i32;
    type SetErrorHandler =
        unsafe extern "C" fn(handler: Option<ErrorHandler>) -> Option<ErrorHandler>;
    type GetGeometry = unsafe extern "C" fn(
        display: *mut c_void,
        drawable: u64,
        root: *mut u64,
        x: *mut i32,
        y: *mut i32,
        width: *mut u32,
        height: *mut u32,
        border: *mut u32,
        depth: *mut u32,
    ) -> i32;
    static X11: OnceLock<Option<libloading::Library>> = OnceLock::new();
    // SAFETY: libX11 is the system's X client library; loading it runs no plug-in code.
    let library = X11
        .get_or_init(|| unsafe { libloading::Library::new("libX11.so.6") }.ok())
        .as_ref()?;
    // SAFETY: the Xlib signatures of these functions.
    let (open, close, sync, set_handler, geometry) = unsafe {
        (
            *library.get::<OpenDisplay>(b"XOpenDisplay\0").ok()?,
            *library.get::<CloseDisplay>(b"XCloseDisplay\0").ok()?,
            *library.get::<SyncFn>(b"XSync\0").ok()?,
            *library.get::<SetErrorHandler>(b"XSetErrorHandler\0").ok()?,
            *library.get::<GetGeometry>(b"XGetGeometry\0").ok()?,
        )
    };
    // SAFETY: a null name opens `DISPLAY`; the display is closed below. The error handler is
    // process-global: ours is installed only around this display's requests and forwards
    // every other connection's errors to the handler it replaced, which is put back before
    // returning. Editors open on one thread, so two queries never overlap.
    unsafe {
        let display = open(core::ptr::null());
        if display.is_null() {
            return None;
        }
        QUERY_DISPLAY.store(display, Ordering::Release);
        let previous = set_handler(Some(ignore_query_errors));
        PREVIOUS_HANDLER.store(previous.map_or(0, |h| h as usize), Ordering::Release);
        let (mut root, mut x, mut y) = (0_u64, 0_i32, 0_i32);
        let (mut width, mut height, mut border, mut depth) = (0_u32, 0_u32, 0_u32, 0_u32);
        let ok = geometry(
            display,
            window,
            &raw mut root,
            &raw mut x,
            &raw mut y,
            &raw mut width,
            &raw mut height,
            &raw mut border,
            &raw mut depth,
        ) != 0;
        // Every reply and error of this connection is in before the handler goes back.
        sync(display, 0);
        set_handler(previous);
        QUERY_DISPLAY.store(core::ptr::null_mut(), Ordering::Release);
        close(display);
        (ok && width > 0 && height > 0).then_some((width, height))
    }
}

/// `struct dl_phdr_info` up to the object's name (glibc; the rest is not read).
#[repr(C)]
struct PhdrInfo {
    addr: usize,
    name: *const c_char,
}

/// glibc `dlopen` flags.
const RTLD_LAZY: i32 = 0x1;
const RTLD_NOLOAD: i32 = 0x4;
const RTLD_NODELETE: i32 = 0x1000;

unsafe extern "C" {
    fn dl_iterate_phdr(
        callback: unsafe extern "C" fn(info: *mut PhdrInfo, size: usize, data: *mut c_void) -> i32,
        data: *mut c_void,
    ) -> i32;
    fn dlopen(file: *const c_char, mode: i32) -> *mut c_void;
}

unsafe extern "C" fn collect_object(info: *mut PhdrInfo, _size: usize, data: *mut c_void) -> i32 {
    // SAFETY: `data` is the `Vec<CString>` of `loaded_objects`; `info` is glibc's record for
    // one loaded object, its name NUL-terminated (empty for the main program).
    unsafe {
        let names = &mut *data.cast::<Vec<CString>>();
        let name = (*info).name;
        if !name.is_null() {
            let name = CStr::from_ptr(name);
            if !name.is_empty() {
                names.push(name.to_owned());
            }
        }
    }
    0
}

/// The file names of every shared object loaded in the process now.
fn loaded_objects() -> Vec<CString> {
    let mut names: Vec<CString> = Vec::new();
    // SAFETY: the callback only reads glibc's records and pushes into `names`, which outlives
    // the call.
    unsafe { dl_iterate_phdr(collect_object, (&raw mut names).cast()) };
    names
}

/// Keeps every shared object loaded since `before` in memory for the rest of the process.
///
/// A UI brings in libraries of its own (its toolkit, the GL driver behind its context) and
/// unloads some of them again when it is cleaned up. Some leave thread-exit destructors or
/// worker threads behind that then jump into unmapped code (seen with Mesa's driver under a
/// DPF UI: the opening thread crashed when it ended). Pinned with `RTLD_NODELETE`, they stay.
fn pin_loaded_since(before: &[CString]) {
    for name in loaded_objects() {
        if before.contains(&name) {
            continue;
        }
        // SAFETY: `RTLD_NOLOAD` only finds an object that is already loaded (it runs no
        // initialiser); the handle is leaked on purpose, the object is pinned.
        unsafe { dlopen(name.as_ptr(), RTLD_LAZY | RTLD_NOLOAD | RTLD_NODELETE) };
    }
}

/// The features handed to the UI, at stable addresses while it lives.
struct UiFeatures {
    _options: UiOptions,
    _resize: Box<Resize>,
    _touch: Box<Touch>,
    _port_map: Box<PortMap>,
    _records: Box<[Feature]>,
    list: Vec<*const Feature>,
}

/// A live X11 UI.
pub(crate) struct X11Ui {
    descriptor: *const UiDescriptor,
    handle: *mut c_void,
    idle: *const IdleInterface,
    resize: *const Resize,
    shared: Box<Shared>,
    _features: UiFeatures,
    /// Keeps the instance (`instance-access`) alive as long as the UI.
    _core: Arc<Core>,
    /// The shared objects loaded before the UI's library: what the UI brought in after them
    /// is pinned before its cleanup (`pin_loaded_since`).
    loaded_before: Vec<CString>,
}

impl UiFactory for X11UiFactory {
    fn open(
        &mut self,
        parent: ParentWindow,
        scale: f64,
        edits: UiEdits,
    ) -> Result<Box<dyn UiDriver>, PluginError> {
        let ParentWindow::X11 { window } = parent else {
            return Err(PluginError::Unsupported);
        };
        let loaded_before = loaded_objects();
        let descriptor = load_descriptor(&self.ui.binary, &self.ui.uri)?;
        let shared = Box::new(Shared {
            edits,
            requested: Cell::new(None),
            size: Cell::new(DEFAULT_SIZE),
            symbols: Arc::clone(&self.symbols),
        });
        let shared_ptr = core::ptr::from_ref(&*shared).cast_mut().cast::<c_void>();
        let resize = Box::new(Resize {
            handle: shared_ptr,
            ui_resize: Some(host_resize),
        });
        let touch = Box::new(Touch {
            handle: shared_ptr,
            touch: Some(host_touch),
        });
        let port_map = Box::new(PortMap {
            handle: shared_ptr,
            port_index: Some(host_port_index),
        });
        let [map, unmap] = self.core.urid_features();
        let options = UiOptions::new(scale);
        #[allow(
            clippy::cast_possible_truncation,
            reason = "an X11 window id is 32 bits; ui:parent passes it as a pointer"
        )]
        let window = window as usize as *mut c_void;
        let records: Box<[Feature]> = Box::new([
            map,
            unmap,
            Feature {
                uri: UI_PARENT.as_ptr(),
                data: window,
            },
            Feature {
                uri: UI_RESIZE.as_ptr(),
                data: core::ptr::from_ref(&*resize).cast_mut().cast(),
            },
            Feature {
                uri: UI_TOUCH.as_ptr(),
                data: core::ptr::from_ref(&*touch).cast_mut().cast(),
            },
            Feature {
                uri: UI_PORT_MAP.as_ptr(),
                data: core::ptr::from_ref(&*port_map).cast_mut().cast(),
            },
            Feature {
                uri: INSTANCE_ACCESS.as_ptr(),
                data: self.core.plugin_handle(),
            },
            Feature {
                uri: UI_IDLE.as_ptr(),
                data: core::ptr::null_mut(),
            },
            options.feature(),
        ]);
        let list = super::lilv_instance::feature_list(&records);
        let features = UiFeatures {
            _options: options,
            _resize: resize,
            _touch: touch,
            _port_map: port_map,
            _records: records,
            list,
        };
        let plugin_uri = CString::new(self.plugin_uri.as_str())
            .map_err(|e| PluginError::LoadFailed(e.to_string()))?;
        let bundle = bundle_path(&self.ui.bundle)?;
        let mut widget: *mut c_void = core::ptr::null_mut();
        // SAFETY: `descriptor` comes from the UI library, which stays loaded; the strings, the
        // features and `shared` outlive the UI (they move into the `X11Ui` that cleans it up).
        let handle = unsafe {
            let d = &*descriptor;
            let instantiate = d
                .instantiate
                .ok_or_else(|| PluginError::LoadFailed("the UI has no instantiate".to_owned()))?;
            instantiate(
                descriptor,
                plugin_uri.as_ptr(),
                bundle.as_ptr(),
                write_port,
                shared_ptr,
                &raw mut widget,
                features.list.as_ptr(),
            )
        };
        if handle.is_null() {
            return Err(PluginError::LoadFailed(format!(
                "the UI {} could not be created",
                self.ui.uri
            )));
        }
        // A UI that did not state its size: the size of its window.
        if shared.requested.get().is_none()
            && let Some(size) = window_size(widget as usize as u64)
        {
            shared.size.set(size);
        }
        // SAFETY: as above; `extension_data` takes static URIs and returns static data.
        let (idle, resize) = unsafe {
            let d = &*descriptor;
            match d.extension_data {
                Some(f) => (
                    f(UI_IDLE.as_ptr()).cast::<IdleInterface>(),
                    f(UI_RESIZE.as_ptr()).cast::<Resize>(),
                ),
                None => (core::ptr::null(), core::ptr::null()),
            }
        };
        Ok(Box::new(X11Ui {
            descriptor,
            handle,
            idle,
            resize,
            shared,
            _features: features,
            _core: Arc::clone(&self.core),
            loaded_before,
        }))
    }
}

/// The UI bundle as the folder path with a trailing slash, as LV2 passes it.
fn bundle_path(bundle: &Path) -> Result<CString, PluginError> {
    let mut text = bundle.to_string_lossy().into_owned();
    if !text.ends_with('/') {
        text.push('/');
    }
    CString::new(text).map_err(|e| PluginError::LoadFailed(e.to_string()))
}

/// The descriptor with URI `uri` from the UI library at `binary`. The library stays loaded.
fn load_descriptor(binary: &Path, uri: &str) -> Result<*const UiDescriptor, PluginError> {
    // SAFETY: loading the UI library runs its initialisers; the plug-in's UI is trusted as the
    // plug-in itself is (it was loaded into this process already).
    let library = unsafe { libloading::Library::new(binary) }
        .map_err(|e| PluginError::LoadFailed(format!("{}: {e}", binary.display())))?;
    // SAFETY: `lv2ui_descriptor` has the LV2 UI signature by the specification.
    let entry: DescriptorFn = unsafe { library.get::<DescriptorFn>(b"lv2ui_descriptor\0") }
        .map(|symbol| *symbol)
        .map_err(|e| PluginError::LoadFailed(format!("{}: {e}", binary.display())))?;
    // The library is never unloaded (module docs): the descriptors stay valid.
    std::mem::forget(library);
    for index in 0..1024 {
        // SAFETY: the entry returns null past the last descriptor.
        let descriptor = unsafe { entry(index) };
        if descriptor.is_null() {
            break;
        }
        // SAFETY: a descriptor of the loaded library with a NUL-terminated URI.
        let matches = unsafe {
            let d = &*descriptor;
            !d.uri.is_null() && CStr::from_ptr(d.uri).to_bytes() == uri.as_bytes()
        };
        if matches {
            return Ok(descriptor);
        }
    }
    Err(PluginError::NotFound(uri.to_owned()))
}

impl X11Ui {
    fn descriptor(&self) -> &UiDescriptor {
        // SAFETY: the UI library is never unloaded.
        unsafe { &*self.descriptor }
    }
}

impl PluginEditor for X11Ui {
    fn size(&self) -> (u32, u32) {
        self.shared.size.get()
    }

    fn can_resize(&self) -> bool {
        // SAFETY: returned by the UI's `extension_data`; static while the library is loaded.
        !self.resize.is_null() && unsafe { (*self.resize).ui_resize.is_some() }
    }

    fn set_size(&mut self, width: u32, height: u32) -> (u32, u32) {
        if self.resize.is_null() {
            return self.size();
        }
        let (Ok(w), Ok(h)) = (i32::try_from(width), i32::try_from(height)) else {
            return self.size();
        };
        // SAFETY: the UI's resize interface, called on its own handle on the main thread.
        let refused = unsafe {
            (*self.resize)
                .ui_resize
                .is_none_or(|resize| resize(self.handle, w, h) != 0)
        };
        if !refused {
            self.shared.size.set((width, height));
        }
        self.size()
    }

    fn set_scale(&mut self, _scale: f64) {}
}

impl UiDriver for X11Ui {
    fn port_event(&mut self, index: u32, value: f32) {
        if let Some(port_event) = self.descriptor().port_event {
            // SAFETY: a live UI handle; the value is one float (protocol 0, 4 bytes).
            unsafe {
                port_event(self.handle, index, 4, 0, core::ptr::from_ref(&value).cast());
            }
        }
    }

    fn idle(&mut self) -> bool {
        if self.idle.is_null() {
            return true;
        }
        // SAFETY: the UI's idle interface on its own live handle, on the main thread.
        unsafe { (*self.idle).idle.is_none_or(|idle| idle(self.handle) == 0) }
    }

    fn take_resize(&mut self) -> Option<(u32, u32)> {
        self.shared.requested.take()
    }
}

impl Drop for X11Ui {
    fn drop(&mut self) {
        pin_loaded_since(&self.loaded_before);
        if let Some(cleanup) = self.descriptor().cleanup {
            // SAFETY: the live UI handle, cleaned up once; the features and `shared` are dropped
            // only after this returns.
            unsafe { cleanup(self.handle) };
        }
    }
}
