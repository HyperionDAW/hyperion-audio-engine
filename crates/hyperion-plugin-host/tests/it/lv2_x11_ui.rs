//! A real LV2 X11 UI (`ui:X11UI`) inside a host window: ZamComp from `zam-plugins` (GPL, a
//! system package used as a test subject only, not linked) in `/usr/lib/lv2`. Needs an X
//! server (`DISPLAY`; WSLg has one). A machine without either skips with a note.
//!
//! The host window is made here through `libX11`, loaded at run time like the host does. The
//! UI's pixels are not read: WSLg's rootless X server keeps windows off its root, where
//! `XGetImage` fails even for `glxgears`.
//!
//! Before the UI's libraries were pinned (`x11_ui::pin_loaded_since`), this test process died
//! with SIGSEGV when the test thread ended: the GL driver the UI had brought in was unloaded
//! with it, and the ending thread ran code at its old, unmapped address (most likely a
//! thread-exit destructor of the driver).

#![allow(
    clippy::print_stderr,
    reason = "test code: the skip note and the measured size"
)]

use core::ffi::{c_char, c_int, c_uint, c_ulong, c_void};
use std::path::Path;
use std::time::{Duration, Instant};

use hyperion_plugin_host::lv2::Lv2Format;
use hyperion_plugin_host::{InstantiateConfig, ParentWindow, PluginFormat};

const BUNDLE: &str = "/usr/lib/lv2/ZamComp.lv2";
const URI: &str = "urn:zamaudio:ZamComp";

type Display = c_void;

/// The leading fields of Xlib's `XWindowAttributes` up to `map_state`, with room for the rest.
#[repr(C)]
struct XWindowAttributesHead {
    x: c_int,
    y: c_int,
    width: c_int,
    height: c_int,
    border_width: c_int,
    depth: c_int,
    visual: *mut c_void,
    root: c_ulong,
    class: c_int,
    bit_gravity: c_int,
    win_gravity: c_int,
    backing_store: c_int,
    backing_planes: c_ulong,
    backing_pixel: c_ulong,
    save_under: c_int,
    colormap: c_ulong,
    map_installed: c_int,
    map_state: c_int,
    _rest: [u8; 128],
}

const IS_VIEWABLE: c_int = 2;

/// The Xlib calls this test makes, from `libX11.so.6`.
struct Xlib {
    _library: libloading::Library,
    init_threads: unsafe extern "C" fn() -> c_int,
    open: unsafe extern "C" fn(*const c_char) -> *mut Display,
    close: unsafe extern "C" fn(*mut Display) -> c_int,
    root: unsafe extern "C" fn(*mut Display) -> c_ulong,
    create: unsafe extern "C" fn(
        *mut Display,
        c_ulong,
        c_int,
        c_int,
        c_uint,
        c_uint,
        c_uint,
        c_ulong,
        c_ulong,
    ) -> c_ulong,
    map: unsafe extern "C" fn(*mut Display, c_ulong) -> c_int,
    destroy: unsafe extern "C" fn(*mut Display, c_ulong) -> c_int,
    sync: unsafe extern "C" fn(*mut Display, c_int) -> c_int,
    query_tree: unsafe extern "C" fn(
        *mut Display,
        c_ulong,
        *mut c_ulong,
        *mut c_ulong,
        *mut *mut c_ulong,
        *mut c_uint,
    ) -> c_int,
    attributes: unsafe extern "C" fn(*mut Display, c_ulong, *mut XWindowAttributesHead) -> c_int,
    free: unsafe extern "C" fn(*mut c_void) -> c_int,
}

impl Xlib {
    fn load() -> Option<Self> {
        // SAFETY: the system's X client library; the signatures are Xlib's.
        unsafe {
            let library = libloading::Library::new("libX11.so.6").ok()?;
            Some(Self {
                init_threads: *library.get(b"XInitThreads\0").ok()?,
                open: *library.get(b"XOpenDisplay\0").ok()?,
                close: *library.get(b"XCloseDisplay\0").ok()?,
                root: *library.get(b"XDefaultRootWindow\0").ok()?,
                create: *library.get(b"XCreateSimpleWindow\0").ok()?,
                map: *library.get(b"XMapWindow\0").ok()?,
                destroy: *library.get(b"XDestroyWindow\0").ok()?,
                sync: *library.get(b"XSync\0").ok()?,
                query_tree: *library.get(b"XQueryTree\0").ok()?,
                attributes: *library.get(b"XGetWindowAttributes\0").ok()?,
                free: *library.get(b"XFree\0").ok()?,
                _library: library,
            })
        }
    }

    /// The children of `window`.
    fn children(&self, display: *mut Display, window: c_ulong) -> Vec<c_ulong> {
        let (mut root, mut parent) = (0, 0);
        let mut list: *mut c_ulong = core::ptr::null_mut();
        let mut count: c_uint = 0;
        // SAFETY: a live display and window; the list is freed with XFree.
        unsafe {
            if (self.query_tree)(
                display,
                window,
                &raw mut root,
                &raw mut parent,
                &raw mut list,
                &raw mut count,
            ) == 0
                || list.is_null()
            {
                return Vec::new();
            }
            let children = core::slice::from_raw_parts(list, count as usize).to_vec();
            (self.free)(list.cast());
            children
        }
    }

    /// `(map_state, width, height)` of `window`.
    fn state(&self, display: *mut Display, window: c_ulong) -> (c_int, c_int, c_int) {
        // SAFETY: plain old data; Xlib fills the fields it declares (fewer than the buffer).
        let mut a: XWindowAttributesHead = unsafe { core::mem::zeroed() };
        // SAFETY: a live display and window.
        unsafe { (self.attributes)(display, window, &raw mut a) };
        (a.map_state, a.width, a.height)
    }

    /// Waits up to two seconds for `window` to have no children.
    fn wait_childless(&self, display: *mut Display, window: c_ulong) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            // SAFETY: a live display.
            unsafe { (self.sync)(display, 0) };
            if self.children(display, window).is_empty() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn zamcomp_x11_ui_opens_inside_the_host_window_and_closes_cleanly() {
    let bundle = Path::new(BUNDLE);
    if !bundle.is_dir() {
        eprintln!("skipped: {BUNDLE} is not installed (package zam-plugins)");
        return;
    }
    if std::env::var_os("DISPLAY").is_none() {
        eprintln!("skipped: no X server (DISPLAY is not set)");
        return;
    }
    let Some(x) = Xlib::load() else {
        eprintln!("skipped: libX11.so.6 is not there");
        return;
    };
    // SAFETY: before the other Xlib calls of this test.
    unsafe { (x.init_threads)() };
    // SAFETY: `DISPLAY` names the server; closed at the end.
    let display = unsafe { (x.open)(core::ptr::null()) };
    assert!(!display.is_null(), "the X server refused the connection");
    // SAFETY: a live display; the window is destroyed at the end.
    let host = unsafe {
        let host = (x.create)(
            display,
            (x.root)(display),
            40,
            40,
            900,
            700,
            0,
            0,
            0x0020_2020,
        );
        (x.map)(display, host);
        (x.sync)(display, 0);
        host
    };

    let format = Lv2Format::new();
    let descriptor = format
        .scan(bundle)
        .unwrap()
        .into_iter()
        .find(|d| d.id == URI)
        .expect("ZamComp in its bundle");
    let mut instance = format
        .instantiate(&descriptor, &InstantiateConfig::new(48_000.0, 64))
        .unwrap();
    let controller = instance.controller.as_mut();
    assert!(controller.has_editor(), "ZamComp declares a ui:X11UI");

    let editor = controller
        .open_editor_scaled(ParentWindow::X11 { window: host }, 1.0)
        .unwrap();
    let (width, height) = editor.size();
    assert!(width >= 100 && height >= 50, "UI size {width}x{height}");
    assert!(
        controller.next_idle_deadline().is_some(),
        "an open UI wants idle"
    );

    // Drive the UI from the controller's idle for about a second, as the host's frame clock
    // does; a parameter change on the way reaches it through the same idle.
    let first = controller.params()[0].id;
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(1_200) {
        controller.idle();
        std::thread::sleep(Duration::from_millis(33));
        if start.elapsed() > Duration::from_millis(600) {
            controller.set_param_value(first, 0.25).unwrap();
        }
    }

    // The UI made one window inside the host window, shown, of the size the editor reports.
    // SAFETY: a live display.
    unsafe { (x.sync)(display, 0) };
    let children = x.children(display, host);
    assert_eq!(children.len(), 1, "UI windows inside the host window");
    let (map_state, ui_width, ui_height) = x.state(display, children[0]);
    assert_eq!(map_state, IS_VIEWABLE, "the UI window is not shown");
    assert_eq!(
        (
            u32::try_from(ui_width).unwrap(),
            u32::try_from(ui_height).unwrap()
        ),
        (width, height),
        "the editor's size is the UI window's"
    );
    eprintln!("ZamComp UI {width}x{height} inside the host window");

    // Closing: the UI's cleanup removes its window; idle afterwards asks for nothing.
    drop(editor);
    controller.idle();
    assert!(
        controller.next_idle_deadline().is_none(),
        "a closed UI wants no idle"
    );
    assert!(
        x.wait_childless(display, host),
        "the UI window outlived the editor"
    );

    // A second open in the same host window works after the first one closed.
    let editor = controller
        .open_editor_scaled(ParentWindow::X11 { window: host }, 1.0)
        .unwrap();
    for _ in 0..10 {
        controller.idle();
        std::thread::sleep(Duration::from_millis(33));
    }
    // SAFETY: a live display.
    unsafe { (x.sync)(display, 0) };
    assert_eq!(x.children(display, host).len(), 1, "reopened UI window");
    drop(editor);
    controller.idle();
    assert!(
        x.wait_childless(display, host),
        "the reopened UI outlived its editor"
    );

    drop(instance);
    // SAFETY: the window and display made above, released once.
    unsafe {
        (x.destroy)(display, host);
        (x.close)(display);
    }
}
