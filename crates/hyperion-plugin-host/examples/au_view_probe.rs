//! Developer tool (macOS): opens the editor of every installed Apple Audio Unit
//! (manufacturer `appl`; effects, music effects and instruments) in a real window, as the
//! application embeds it (`PluginController::open_editor` with an AppKit parent), and prints per
//! unit which view it got (the unit's own Cocoa view or Apple's generic one) and its size.
//! `--shots <folder>` also saves a PNG of each window's content, drawn in this process. Needs the logged-in
//! GUI session (WindowServer).
//!
//! ```text
//! au_view_probe [--shots <folder>] [--limit N]
//! ```

#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "developer tool: console report"
)]

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("au_view_probe runs on macOS only");
}

#[cfg(target_os = "macos")]
fn main() {
    mac::run();
}

#[cfg(target_os = "macos")]
mod mac {
    use core::ffi::{c_char, c_void};
    use std::path::{Path, PathBuf};

    use hyperion_plugin_host::au::{AuFormat, descriptor};
    use hyperion_plugin_host::{InstantiateConfig, ParentWindow, PluginFormat};

    type Id = *mut c_void;
    type Sel = *const c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NsRect {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    }

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> Id;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_msgSend();
    }

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    fn sel(name: &[u8]) -> Sel {
        // SAFETY: NUL-terminated name.
        unsafe { sel_registerName(name.as_ptr().cast()) }
    }

    fn class(name: &[u8]) -> Id {
        // SAFETY: NUL-terminated name.
        unsafe { objc_getClass(name.as_ptr().cast()) }
    }

    fn send(receiver: Id, name: &[u8]) -> Id {
        // SAFETY: methods without arguments returning an object or nothing (ignored).
        let f: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { core::mem::transmute(objc_msgSend as *const ()) };
        // SAFETY: as above.
        unsafe { f(receiver, sel(name)) }
    }

    /// A titled window at 100,100 of `width` x `height` points, shown without activation.
    fn window(width: f64, height: f64) -> Id {
        let alloc = send(class(b"NSWindow\0"), b"alloc\0");
        // `initWithContentRect:styleMask:backing:defer:`
        let init: unsafe extern "C" fn(Id, Sel, NsRect, u64, u64, i8) -> Id =
            // SAFETY: the method's signature; NSRect is passed by value (in memory on x86_64,
            // which the C ABI of this declaration matches).
            unsafe { core::mem::transmute(objc_msgSend as *const ()) };
        let rect = NsRect {
            x: 100.0,
            y: 100.0,
            width,
            height,
        };
        // SAFETY: as above; style 1 = titled, backing 2 = buffered.
        let window = unsafe {
            init(
                alloc,
                sel(b"initWithContentRect:styleMask:backing:defer:\0"),
                rect,
                1,
                2,
                0,
            )
        };
        send(window, b"orderFrontRegardless\0");
        window
    }

    /// Lets AppKit draw for `seconds`.
    fn pump(seconds: f64) {
        let date: unsafe extern "C" fn(Id, Sel, f64) -> Id =
            // SAFETY: `+[NSDate dateWithTimeIntervalSinceNow:]`.
            unsafe { core::mem::transmute(objc_msgSend as *const ()) };
        // SAFETY: as above.
        let until = unsafe {
            date(
                class(b"NSDate\0"),
                sel(b"dateWithTimeIntervalSinceNow:\0"),
                seconds,
            )
        };
        let run: unsafe extern "C" fn(Id, Sel, Id) =
            // SAFETY: `-[NSRunLoop runUntilDate:]`.
            unsafe { core::mem::transmute(objc_msgSend as *const ()) };
        let loop_ = send(class(b"NSRunLoop\0"), b"currentRunLoop\0");
        // SAFETY: as above.
        unsafe { run(loop_, sel(b"runUntilDate:\0"), until) };
    }

    #[allow(dead_code, reason = "kept for a screencapture with permission")]
    fn window_number(window: Id) -> i64 {
        let f: unsafe extern "C" fn(Id, Sel) -> i64 =
            // SAFETY: `-[NSWindow windowNumber]` returns an NSInteger.
            unsafe { core::mem::transmute(objc_msgSend as *const ()) };
        // SAFETY: as above.
        unsafe { f(window, sel(b"windowNumber\0")) }
    }

    /// Saves what `view` draws as a PNG (drawn in this process, so no screen recording
    /// permission is needed).
    fn shot(view: Id, folder: &Path, name: &str) {
        let file: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let path = folder.join(format!("{file}.png"));
        #[cfg(target_arch = "x86_64")]
        let bounds = {
            let mut bounds = NsRect {
                x: 0.0,
                y: 0.0,
                width: 0.0,
                height: 0.0,
            };
            unsafe extern "C" {
                fn objc_msgSend_stret();
            }
            let f: unsafe extern "C" fn(*mut NsRect, Id, Sel) =
                // SAFETY: `-[NSView bounds]` returns an NSRect in memory on x86_64.
                unsafe { core::mem::transmute(objc_msgSend_stret as *const ()) };
            // SAFETY: as above.
            unsafe { f(&raw mut bounds, view, sel(b"bounds\0")) };
            bounds
        };
        #[cfg(not(target_arch = "x86_64"))]
        let bounds = {
            let f: unsafe extern "C" fn(Id, Sel) -> NsRect =
                // SAFETY: `-[NSView bounds]`.
                unsafe { core::mem::transmute(objc_msgSend as *const ()) };
            // SAFETY: as above.
            unsafe { f(view, sel(b"bounds\0")) }
        };
        let with_rect: unsafe extern "C" fn(Id, Sel, NsRect) -> Id =
            // SAFETY: `-[NSView bitmapImageRepForCachingDisplayInRect:]`.
            unsafe { core::mem::transmute(objc_msgSend as *const ()) };
        // SAFETY: as above.
        let rep = unsafe {
            with_rect(
                view,
                sel(b"bitmapImageRepForCachingDisplayInRect:\0"),
                bounds,
            )
        };
        if rep.is_null() {
            return;
        }
        let cache: unsafe extern "C" fn(Id, Sel, NsRect, Id) =
            // SAFETY: `-[NSView cacheDisplayInRect:toBitmapImageRep:]`.
            unsafe { core::mem::transmute(objc_msgSend as *const ()) };
        // SAFETY: as above.
        unsafe {
            cache(
                view,
                sel(b"cacheDisplayInRect:toBitmapImageRep:\0"),
                bounds,
                rep,
            )
        };
        let png: unsafe extern "C" fn(Id, Sel, u64, Id) -> Id =
            // SAFETY: `-[NSBitmapImageRep representationUsingType:properties:]` (4 = PNG).
            unsafe { core::mem::transmute(objc_msgSend as *const ()) };
        let empty = send(class(b"NSDictionary\0"), b"dictionary\0");
        // SAFETY: as above.
        let data = unsafe { png(rep, sel(b"representationUsingType:properties:\0"), 4, empty) };
        if data.is_null() {
            return;
        }
        let bytes: unsafe extern "C" fn(Id, Sel) -> *const u8 =
            // SAFETY: `-[NSData bytes]`.
            unsafe { core::mem::transmute(objc_msgSend as *const ()) };
        let length: unsafe extern "C" fn(Id, Sel) -> usize =
            // SAFETY: `-[NSData length]`.
            unsafe { core::mem::transmute(objc_msgSend as *const ()) };
        // SAFETY: the data object owns `length` bytes at `bytes`.
        let slice = unsafe {
            core::slice::from_raw_parts(
                bytes(data, sel(b"bytes\0")),
                length(data, sel(b"length\0")),
            )
        };
        let _ = std::fs::write(path, slice);
    }

    pub(super) fn run() {
        let mut args = std::env::args().skip(1);
        let mut shots: Option<PathBuf> = None;
        let mut limit = usize::MAX;
        while let Some(a) = args.next() {
            match a.as_str() {
                "--shots" => shots = args.next().map(PathBuf::from),
                "--limit" => limit = args.next().and_then(|v| v.parse().ok()).unwrap_or(limit),
                _ => {}
            }
        }
        if let Some(folder) = &shots {
            let _ = std::fs::create_dir_all(folder);
        }
        send(class(b"NSApplication\0"), b"sharedApplication\0");
        let format = AuFormat::new();
        let apple = hyperion_plugin_host::au::four_cc(b"appl");
        let units: Vec<_> = format
            .installed()
            .into_iter()
            .filter(|u| u.component.manufacturer == apple)
            .take(limit)
            .collect();
        let (mut own, mut generic, mut failed) = (0, 0, 0);
        for info in &units {
            let d = descriptor(info);
            let mut instance = match format.instantiate(&d, &InstantiateConfig::new(48_000.0, 512))
            {
                Ok(i) => i,
                Err(e) => {
                    println!("{}\topen failed: {e}", d.name);
                    failed += 1;
                    continue;
                }
            };
            let window = window(640.0, 480.0);
            let content = send(window, b"contentView\0");
            match instance
                .controller
                .open_editor(ParentWindow::AppKit { ns_view: content })
            {
                Ok(mut editor) => {
                    let (w, h) = editor.size();
                    let kind = if editor.can_resize() {
                        "generic"
                    } else {
                        "own"
                    };
                    if editor.can_resize() {
                        generic += 1;
                        editor.set_size(640, 480);
                    } else {
                        own += 1;
                    }
                    pump(0.5);
                    if let Some(folder) = &shots {
                        shot(content, folder, &d.name);
                    }
                    println!("{}\t{kind}\t{w}x{h}", d.name);
                    drop(editor);
                }
                Err(e) => {
                    println!("{}\teditor failed: {e}", d.name);
                    failed += 1;
                }
            }
            send(window, b"close\0");
            drop(instance);
            pump(0.05);
        }
        println!(
            "units {}, own view {own}, generic view {generic}, failed {failed}",
            units.len()
        );
    }
}
