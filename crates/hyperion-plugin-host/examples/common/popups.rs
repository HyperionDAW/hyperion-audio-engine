//! Top-level windows of the developer tools (shared by `scan_installed` and `plugin_sweep`):
//! the windows a plug-in opens on its own (licence, activation) and a host container window
//! shown without activation for editors.
#![allow(dead_code, reason = "each tool uses part of it")]

#[cfg(windows)]
pub(crate) mod popups {
    use std::collections::HashSet;

    use hyperion_plugin_host::{ParentWindow, PluginError};
    use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumWindows,
        GetClassNameW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible, MSG, PM_REMOVE,
        PeekMessageW, PostMessageW, RegisterClassExW, SW_SHOWNOACTIVATE, ShowWindow,
        TranslateMessage, WM_CLOSE, WNDCLASSEXW, WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW,
    };

    unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> windows_sys::core::BOOL {
        let mut pid = 0;
        // SAFETY: plain query on a window handed out by `EnumWindows`.
        unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
        // SAFETY: plain query.
        if pid == std::process::id() && unsafe { IsWindowVisible(hwnd) } != 0 {
            // SAFETY: `data` is the `HashSet` passed by `visible_windows`.
            let set = unsafe { &mut *(data as *mut HashSet<usize>) };
            set.insert(hwnd as usize);
        }
        1
    }

    /// Visible top-level windows (class, title) of processes whose executable is `file_name`.
    pub(crate) fn windows_of(file_name: &str) -> Vec<(String, String)> {
        let mut all: Vec<usize> = Vec::new();
        // SAFETY: the callback only touches `all` during the call.
        unsafe { EnumWindows(Some(collect_any), (&raw mut all) as LPARAM) };
        all.into_iter()
            .filter(|&hwnd| {
                process_file(hwnd as HWND).is_some_and(|f| f.eq_ignore_ascii_case(file_name))
            })
            .map(|hwnd| {
                let mut class = [0u16; 128];
                let mut title = [0u16; 256];
                // SAFETY: valid window handle (it may have closed: then the calls return 0) and
                // buffers of the given lengths.
                let (c, t) = unsafe {
                    (
                        GetClassNameW(hwnd as HWND, class.as_mut_ptr(), class.len() as i32),
                        GetWindowTextW(hwnd as HWND, title.as_mut_ptr(), title.len() as i32),
                    )
                };
                (
                    String::from_utf16_lossy(&class[..c.max(0) as usize]),
                    String::from_utf16_lossy(&title[..t.max(0) as usize]),
                )
            })
            .collect()
    }

    unsafe extern "system" fn collect_any(hwnd: HWND, data: LPARAM) -> windows_sys::core::BOOL {
        // SAFETY: plain query.
        if unsafe { IsWindowVisible(hwnd) } != 0 {
            // SAFETY: `data` is the `Vec` passed by `windows_of`.
            let all = unsafe { &mut *(data as *mut Vec<usize>) };
            all.push(hwnd as usize);
        }
        1
    }

    /// File name of the executable of the process that owns `hwnd`.
    fn process_file(hwnd: HWND) -> Option<String> {
        let mut pid = 0;
        // SAFETY: plain query.
        unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
        // SAFETY: query-only access to another process; the handle is closed below.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return None;
        }
        let mut path = [0u16; 1024];
        let mut len = path.len() as u32;
        // SAFETY: a valid process handle and a buffer of `len` characters.
        let ok = unsafe {
            QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, path.as_mut_ptr(), &raw mut len)
        };
        // SAFETY: the handle opened above.
        unsafe { CloseHandle(process) };
        (ok != 0).then(|| {
            let path = String::from_utf16_lossy(&path[..len as usize]);
            path.rsplit('\\').next().unwrap_or_default().to_owned()
        })
    }

    /// Visible top-level windows of this process.
    pub(crate) fn visible_windows() -> HashSet<usize> {
        let mut set = HashSet::new();
        // SAFETY: the callback only touches `set` during the call.
        unsafe { EnumWindows(Some(collect), (&raw mut set) as LPARAM) };
        set
    }

    /// Class and title of the visible top-level windows of this process that appeared since
    /// `before` (empty when none), after pumping this thread's messages. Windows the system's
    /// text input services create in the process when a plug-in's text field takes focus (the
    /// input indicator overlay) are not the plug-in's and are left out.
    pub(crate) fn describe_new(before: &HashSet<usize>) -> Vec<String> {
        pump();
        visible_windows()
            .difference(before)
            .filter(|&&hwnd| !is_input_indicator(hwnd as HWND))
            .map(|&hwnd| {
                let mut class = [0u16; 128];
                let mut title = [0u16; 256];
                // SAFETY: a window handle (it may have closed: then the calls return 0) and
                // buffers of the given lengths.
                let (c, t) = unsafe {
                    (
                        GetClassNameW(hwnd as HWND, class.as_mut_ptr(), class.len() as i32),
                        GetWindowTextW(hwnd as HWND, title.as_mut_ptr(), title.len() as i32),
                    )
                };
                format!(
                    "{} '{}'",
                    String::from_utf16_lossy(&class[..c.max(0) as usize]),
                    String::from_utf16_lossy(&title[..t.max(0) as usize])
                )
            })
            .collect()
    }

    /// The system's input indicator windows (class names seen in a sweep).
    fn is_input_indicator(hwnd: HWND) -> bool {
        let mut class = [0u16; 128];
        // SAFETY: a window handle (0 is returned if it closed) and a buffer of the given length.
        let c = unsafe { GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32) };
        let class = String::from_utf16_lossy(&class[..c.max(0) as usize]);
        matches!(
            class.as_str(),
            "UAC_InputIndicatorOverlayWnd" | "UAC Input Indicator"
        )
    }

    /// Closes visible top-level windows that appeared since `before`; returns how many.
    pub(crate) fn close_new(before: &HashSet<usize>) -> usize {
        pump();
        let new: Vec<usize> = visible_windows().difference(before).copied().collect();
        for &hwnd in &new {
            // SAFETY: a window of this process; closing is a request it may refuse.
            unsafe { PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0) };
        }
        pump();
        new.len()
    }

    /// Pumps this thread's messages for about `time`.
    pub(crate) fn pump_for(time: std::time::Duration) {
        let until = std::time::Instant::now() + time;
        loop {
            pump();
            if std::time::Instant::now() >= until {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn pump() {
        // SAFETY: an all-zero `MSG` is valid output storage.
        let mut msg: MSG = unsafe { core::mem::zeroed() };
        // SAFETY: plain message loop calls on this thread's queue.
        while unsafe { PeekMessageW(&raw mut msg, core::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            // SAFETY: a message just taken from the queue.
            unsafe {
                TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
            }
        }
    }

    /// Runs `f` with a host container window shown without activation, then destroys it.
    pub(crate) fn with_host_window<R>(
        f: impl FnOnce(ParentWindow) -> Result<R, PluginError>,
    ) -> Result<R, PluginError> {
        let class: Vec<u16> = "HyperionScanHostWindow\0".encode_utf16().collect();
        // SAFETY: the module handle of this executable.
        let instance = unsafe { GetModuleHandleW(core::ptr::null()) };
        let desc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(DefWindowProcW),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            // SAFETY: an all-zero `WNDCLASSEXW` is a valid "no extra" value for the rest.
            ..unsafe { core::mem::zeroed() }
        };
        // SAFETY: valid class description; a second registration fails harmlessly.
        unsafe { RegisterClassExW(&raw const desc) };
        // SAFETY: a top-level window of the registered class on this thread.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                40,
                40,
                1200,
                900,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                instance,
                core::ptr::null(),
            )
        };
        if hwnd.is_null() {
            return Err(PluginError::Rejected("no host window".to_owned()));
        }
        // SAFETY: our window; shown without taking the user's focus.
        unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
        pump();
        let result = f(ParentWindow::Win32 {
            hwnd: hwnd as isize,
        });
        pump();
        // SAFETY: our window, on this thread.
        unsafe { DestroyWindow(hwnd) };
        pump();
        result
    }
}

/// macOS: the editor goes into the content view of a titled AppKit window (shown without
/// activation); the run loop is pumped while the tool waits. The other window queries are not
/// offered here (no foreign-window enumeration without the Accessibility permission).
#[cfg(target_os = "macos")]
pub(crate) mod popups {
    use core::ffi::{c_char, c_void};
    use std::collections::HashSet;

    use hyperion_plugin_host::{ParentWindow, PluginError};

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

    pub(crate) fn visible_windows() -> HashSet<usize> {
        HashSet::new()
    }

    pub(crate) fn windows_of(_file_name: &str) -> Vec<(String, String)> {
        Vec::new()
    }

    pub(crate) fn close_new(_before: &HashSet<usize>) -> usize {
        0
    }

    pub(crate) fn describe_new(_before: &HashSet<usize>) -> Vec<String> {
        Vec::new()
    }

    /// Lets AppKit and the plug-in's timers run for `time`.
    pub(crate) fn pump_for(time: std::time::Duration) {
        let date: unsafe extern "C" fn(Id, Sel, f64) -> Id =
            // SAFETY: `+[NSDate dateWithTimeIntervalSinceNow:]`.
            unsafe { core::mem::transmute(objc_msgSend as *const ()) };
        // SAFETY: as above.
        let until = unsafe {
            date(
                class(b"NSDate\0"),
                sel(b"dateWithTimeIntervalSinceNow:\0"),
                time.as_secs_f64(),
            )
        };
        let run: unsafe extern "C" fn(Id, Sel, Id) =
            // SAFETY: `-[NSRunLoop runUntilDate:]`.
            unsafe { core::mem::transmute(objc_msgSend as *const ()) };
        let run_loop = send(class(b"NSRunLoop\0"), b"currentRunLoop\0");
        // SAFETY: as above.
        unsafe { run(run_loop, sel(b"runUntilDate:\0"), until) };
    }

    /// Whether `parent` (a view) holds a visible subview: the plug-in's editor view.
    pub(crate) fn child_visible(parent: ParentWindow) -> Option<bool> {
        let ParentWindow::AppKit { ns_view } = parent else {
            return None;
        };
        let subviews = send(ns_view, b"subviews\0");
        let count: unsafe extern "C" fn(Id, Sel) -> usize =
            // SAFETY: `-[NSArray count]` returns an NSUInteger.
            unsafe { core::mem::transmute(objc_msgSend as *const ()) };
        let at: unsafe extern "C" fn(Id, Sel, usize) -> Id =
            // SAFETY: `-[NSArray objectAtIndex:]`.
            unsafe { core::mem::transmute(objc_msgSend as *const ()) };
        let hidden: unsafe extern "C" fn(Id, Sel) -> i8 =
            // SAFETY: `-[NSView isHidden]` returns a BOOL.
            unsafe { core::mem::transmute(objc_msgSend as *const ()) };
        // SAFETY: `subviews` is the view's NSArray; indices below its count.
        let n = unsafe { count(subviews, sel(b"count\0")) };
        Some((0..n).any(|i| {
            // SAFETY: as above.
            let v = unsafe { at(subviews, sel(b"objectAtIndex:\0"), i) };
            // SAFETY: an NSView of that array.
            !v.is_null() && unsafe { hidden(v, sel(b"isHidden\0")) } == 0
        }))
    }

    /// Runs `f` with the content view of a new 800 x 600 window as the parent; the window is
    /// closed (and released by AppKit) afterwards.
    pub(crate) fn with_host_window<R>(
        f: impl FnOnce(ParentWindow) -> Result<R, PluginError>,
    ) -> Result<R, PluginError> {
        send(class(b"NSApplication\0"), b"sharedApplication\0");
        let alloc = send(class(b"NSWindow\0"), b"alloc\0");
        // `initWithContentRect:styleMask:backing:defer:`
        let init: unsafe extern "C" fn(Id, Sel, NsRect, u64, u64, i8) -> Id =
            // SAFETY: the method's signature; NSRect is passed by value.
            unsafe { core::mem::transmute(objc_msgSend as *const ()) };
        let rect = NsRect {
            x: 100.0,
            y: 100.0,
            width: 800.0,
            height: 600.0,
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
        if window.is_null() {
            return Err(PluginError::Unsupported);
        }
        send(window, b"orderFrontRegardless\0");
        let view = send(window, b"contentView\0");
        let result = if view.is_null() {
            Err(PluginError::Unsupported)
        } else {
            f(ParentWindow::AppKit { ns_view: view })
        };
        send(window, b"close\0");
        pump_for(std::time::Duration::from_millis(20));
        result
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
pub(crate) mod popups {
    use std::collections::HashSet;

    use hyperion_plugin_host::{ParentWindow, PluginError};

    pub(crate) fn visible_windows() -> HashSet<usize> {
        HashSet::new()
    }

    pub(crate) fn windows_of(_file_name: &str) -> Vec<(String, String)> {
        Vec::new()
    }

    pub(crate) fn close_new(_before: &HashSet<usize>) -> usize {
        0
    }

    pub(crate) fn describe_new(_before: &HashSet<usize>) -> Vec<String> {
        Vec::new()
    }

    pub(crate) fn pump_for(time: std::time::Duration) {
        std::thread::sleep(time);
    }

    pub(crate) fn with_host_window<R>(
        _f: impl FnOnce(ParentWindow) -> Result<R, PluginError>,
    ) -> Result<R, PluginError> {
        Err(PluginError::Unsupported)
    }
}

/// Saves the client area of window `hwnd` (with its child windows) as a PNG, painted through
/// `PrintWindow` so it works on a desktop that is not shown. Diagnostic for the hand-run tools.
#[cfg(windows)]
#[allow(
    dead_code,
    reason = "not every tool that includes this module takes screenshots"
)]
pub(crate) fn save_window_png(hwnd: isize, path: &std::path::Path) -> Result<(), String> {
    use windows_sys::Win32::Foundation::{HWND, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
        DeleteDC, DeleteObject, GdiFlush, SelectObject,
    };
    use windows_sys::Win32::Storage::Xps::PrintWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect;
    /// `PW_CLIENTONLY | PW_RENDERFULLCONTENT`.
    const FLAGS: u32 = 1 | 2;
    let hwnd = hwnd as HWND;
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: a window of this thread; `rect` is ours.
    unsafe { GetClientRect(hwnd, &raw mut rect) };
    let (width, height) = (
        u32::try_from(rect.right).unwrap_or(0),
        u32::try_from(rect.bottom).unwrap_or(0),
    );
    if width == 0 || height == 0 {
        return Err("empty window".to_owned());
    }
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            // SAFETY: an all-zero header is a valid "defaults" value for the rest.
            ..unsafe { core::mem::zeroed() }
        },
        // SAFETY: no colour table for a 32-bit bitmap.
        bmiColors: unsafe { core::mem::zeroed() },
    };
    let mut bits: *mut core::ffi::c_void = core::ptr::null_mut();
    // SAFETY: a memory DC and a 32-bit DIB section of the client size; released below.
    let (dc, bitmap) = unsafe {
        let dc = CreateCompatibleDC(core::ptr::null_mut());
        let bitmap = CreateDIBSection(
            dc,
            &raw const info,
            DIB_RGB_COLORS,
            &raw mut bits,
            core::ptr::null_mut(),
            0,
        );
        (dc, bitmap)
    };
    if dc.is_null() || bitmap.is_null() || bits.is_null() {
        return Err("no bitmap".to_owned());
    }
    // SAFETY: our DC and bitmap; the window paints into it; the section holds width * height
    // BGRX pixels until the bitmap is deleted.
    let rgba: Vec<u8> = unsafe {
        let previous = SelectObject(dc, bitmap);
        PrintWindow(hwnd, dc, FLAGS);
        GdiFlush();
        let bgrx = std::slice::from_raw_parts(bits.cast::<u8>(), (width * height * 4) as usize);
        let rgba = bgrx
            .chunks_exact(4)
            .flat_map(|p| [p[2], p[1], p[0], 255])
            .collect();
        SelectObject(dc, previous);
        DeleteObject(bitmap);
        DeleteDC(dc);
        rgba
    };
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(&rgba).map_err(|e| e.to_string())
}
