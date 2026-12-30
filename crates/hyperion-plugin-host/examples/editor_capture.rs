//! Captures hosted plug-in editor windows to PNG files (developer tool). An
//! example, so it is never part of a release build.
//!
//! ```text
//! editor_capture <out-dir> <module>[::<class name>] [<module>[::<class name>] ...]
//!                [--hold <seconds>] [--size WxH]
//! ```
//!
//! Every module (VST3 `.vst3`, CLAP `.clap`) is instantiated in process (48 kHz, 256 frames,
//! default layout; the first class unless `::<class name>` picks one) and its editor is opened
//! as a child of its own container in one host window, as tabs: only the active container is
//! shown. Each tab is shown in turn, given `--hold` seconds (default 1.5) of message pumping and
//! plug-in idle to paint, and captured whole (the editor with its child windows) to
//! `<out-dir>/<n>-<plug-in name>.png`; with more than one module the first tab is shown again
//! and captured to `<n>-<name>-back.png` (the switch back). A picture of one colour is reported
//! as blank. `PrintWindow` paints into a memory bitmap, so the windows may stay on a desktop
//! that is not shown. Runs third-party code, so it is never part of the test suite. Windows only.

#![allow(
    clippy::print_stdout,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    reason = "developer tool: console report, small window sizes"
)]

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    match capture::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            println!("error: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(windows))]
fn main() {
    println!("editor_capture: Windows only");
}

#[cfg(windows)]
mod capture {
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use hyperion_plugin_host::{
        ClapFormat, InstantiateConfig, ParentWindow, PluginController, PluginEditor, PluginFormat,
        PluginInstance, Vst3Format,
    };
    use windows_sys::Win32::Foundation::{HWND, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLACK_BRUSH, CreateCompatibleDC, CreateDIBSection,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetStockObject, SelectObject,
    };
    use windows_sys::Win32::Storage::Xps::PrintWindow;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, MSG,
        PM_REMOVE, PeekMessageW, RegisterClassExW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOZORDER, SetWindowPos, ShowWindow, TranslateMessage, WNDCLASSEXW,
        WS_CHILD, WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW,
    };

    const RATE: f64 = 48_000.0;
    const FRAMES: u32 = 256;
    /// `PW_CLIENTONLY`: the client area only.
    const PW_CLIENTONLY: u32 = 1;
    /// `PW_RENDERFULLCONTENT`: the window as composed, child windows and GPU-drawn content
    /// included (Windows 8.1 and later).
    const PW_RENDERFULLCONTENT: u32 = 2;

    struct Options {
        out: PathBuf,
        modules: Vec<(PathBuf, Option<String>)>,
        hold: Duration,
        size: (i32, i32),
    }

    fn options() -> Result<Options, String> {
        let usage =
            "usage: editor_capture <out-dir> <module>[::<class>] ... [--hold S] [--size WxH]";
        let mut args = std::env::args().skip(1);
        let out = PathBuf::from(args.next().ok_or(usage)?);
        let mut o = Options {
            out,
            modules: Vec::new(),
            hold: Duration::from_millis(1500),
            size: (800, 600),
        };
        while let Some(a) = args.next() {
            match a.as_str() {
                "--hold" => {
                    let s: f64 = args
                        .next()
                        .and_then(|v| v.parse().ok())
                        .ok_or("--hold needs seconds")?;
                    o.hold = Duration::from_secs_f64(s.max(0.0));
                }
                "--size" => {
                    let v = args.next().ok_or("--size needs WxH")?;
                    let (w, h) = v.split_once('x').ok_or("--size needs WxH")?;
                    o.size = (
                        w.parse().map_err(|_| "bad width")?,
                        h.parse().map_err(|_| "bad height")?,
                    );
                }
                other if other.starts_with("--") => return Err(format!("unknown option {other}")),
                module => {
                    let (path, class) = match module.split_once("::") {
                        Some((p, c)) => (p, Some(c.to_owned())),
                        None => (module, None),
                    };
                    o.modules.push((PathBuf::from(path), class));
                }
            }
        }
        if o.modules.is_empty() {
            return Err(usage.to_owned());
        }
        Ok(o)
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    /// A window of this process, destroyed on drop.
    struct Window(HWND);

    impl Window {
        /// A hidden top-level host window, or a hidden child container of `parent`.
        fn new(parent: Option<&Window>, w: i32, h: i32) -> Self {
            let class = wide("HyperionEditorCapture");
            // SAFETY: the module handle of this executable.
            let instance = unsafe { GetModuleHandleW(core::ptr::null()) };
            let desc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(DefWindowProcW),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                // Black where no editor paints: an editor that draws nothing comes out blank
                // instead of showing whatever the surface held before.
                // SAFETY: a stock object, never deleted.
                hbrBackground: unsafe { GetStockObject(BLACK_BRUSH) },
                // SAFETY: an all-zero `WNDCLASSEXW` is a valid "no extra" value for the rest.
                ..unsafe { core::mem::zeroed() }
            };
            // SAFETY: a valid class description; registering it twice fails harmlessly.
            unsafe { RegisterClassExW(&raw const desc) };
            let (style, parent) = match parent {
                None => (WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN, core::ptr::null_mut()),
                Some(p) => (WS_CHILD | WS_CLIPCHILDREN, p.0),
            };
            let title = wide("HyperION editor capture");
            // SAFETY: a window of the class registered above, created on this thread.
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    class.as_ptr(),
                    title.as_ptr(),
                    style,
                    0,
                    0,
                    w,
                    h,
                    parent,
                    core::ptr::null_mut(),
                    instance,
                    core::ptr::null(),
                )
            };
            assert!(!hwnd.is_null(), "window");
            Self(hwnd)
        }

        fn show(&self, on: bool) {
            // SAFETY: our window; shown without taking focus.
            unsafe { ShowWindow(self.0, if on { SW_SHOWNOACTIVATE } else { SW_HIDE }) };
        }

        fn resize(&self, w: i32, h: i32) {
            // SAFETY: our window.
            unsafe {
                SetWindowPos(
                    self.0,
                    core::ptr::null_mut(),
                    0,
                    0,
                    w,
                    h,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }

        fn client_size(&self) -> (u32, u32) {
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            // SAFETY: our window and a valid out pointer.
            unsafe { GetClientRect(self.0, &raw mut rect) };
            (
                (rect.right - rect.left).max(1) as u32,
                (rect.bottom - rect.top).max(1) as u32,
            )
        }
    }

    impl Drop for Window {
        fn drop(&mut self) {
            // SAFETY: our window, on its thread.
            unsafe { DestroyWindow(self.0) };
        }
    }

    /// Pumps this thread's window messages and idles every plug-in for `time`.
    fn hold(controllers: &mut [Box<dyn PluginController>], time: Duration) {
        let end = Instant::now() + time;
        // SAFETY: an all-zero `MSG` is valid output storage.
        let mut msg: MSG = unsafe { core::mem::zeroed() };
        loop {
            // SAFETY: a plain message loop on this thread's queue.
            while unsafe { PeekMessageW(&raw mut msg, core::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0
            {
                // SAFETY: a message just taken from the queue.
                unsafe {
                    TranslateMessage(&raw const msg);
                    DispatchMessageW(&raw const msg);
                }
            }
            for c in controllers.iter_mut() {
                c.idle();
            }
            if Instant::now() >= end {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    /// The client area of `window` as RGBA8 rows, top to bottom, printed with `flags`;
    /// `None` when `PrintWindow` refused. The print runs under the plug-in's crash shield.
    fn print(
        controller: &mut dyn PluginController,
        window: &Window,
        flags: u32,
    ) -> Option<(u32, u32, Vec<u8>)> {
        let (width, height) = window.client_size();
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                // Negative: rows run top to bottom.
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
        // SAFETY: a memory DC and a 32-bit DIB section of the client size; both are released
        // below.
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
            return None;
        }
        // SAFETY: our DC and bitmap.
        let previous = unsafe { SelectObject(dc, bitmap) };
        let mut printed = 0;
        let hwnd = window.0;
        let shielded = controller.run_shielded(&mut || {
            // SAFETY: a live window of this thread painting into our memory DC.
            printed = unsafe { PrintWindow(hwnd, dc, flags) };
        });
        let picture = (shielded.is_ok() && printed != 0).then(|| {
            // SAFETY: GDI has finished drawing after the flush; the section holds
            // width * height BGRX pixels until the bitmap is deleted below.
            let bgrx = unsafe {
                GdiFlush();
                std::slice::from_raw_parts(bits.cast::<u8>(), (width * height * 4) as usize)
            };
            let rgba = bgrx
                .chunks_exact(4)
                .flat_map(|p| [p[2], p[1], p[0], 255])
                .collect::<Vec<u8>>();
            (width, height, rgba)
        });
        // SAFETY: our objects; the bitmap is selected out before it is deleted.
        unsafe {
            SelectObject(dc, previous);
            DeleteObject(bitmap);
            DeleteDC(dc);
        }
        picture
    }

    /// Whether every pixel has the same colour (nothing was painted).
    fn is_blank(rgba: &[u8]) -> bool {
        rgba.chunks_exact(4).all(|p| p == &rgba[..4])
    }

    /// Captures `window` (the whole composed window first, the plain client print when that
    /// is blank or refused) to `file`; prints the result.
    fn shoot(controller: &mut dyn PluginController, window: &Window, file: &Path) {
        let full = print(controller, window, PW_CLIENTONLY | PW_RENDERFULLCONTENT);
        let picture = match full {
            Some(p) if !is_blank(&p.2) => Some(p),
            other => print(controller, window, PW_CLIENTONLY).or(other),
        };
        let Some((w, h, rgba)) = picture else {
            println!("{}: PrintWindow refused", file.display());
            return;
        };
        match write_png(file, w, h, &rgba) {
            Ok(()) => println!(
                "{}: {w}x{h}{}",
                file.display(),
                if is_blank(&rgba) { " (blank)" } else { "" }
            ),
            Err(e) => println!("{}: not written: {e}", file.display()),
        }
    }

    fn write_png(file: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
        let out = std::fs::File::create(file).map_err(|e| e.to_string())?;
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(out), width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
        writer.write_image_data(rgba).map_err(|e| e.to_string())
    }

    fn instantiate(path: &Path, class: Option<&str>) -> Result<PluginInstance, String> {
        let clap = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("clap"));
        let format: Box<dyn PluginFormat> = if clap {
            Box::new(ClapFormat::new())
        } else {
            Box::new(Vst3Format::new())
        };
        let list = format.scan(path).map_err(|e| e.to_string())?;
        let descriptor = list
            .iter()
            .find(|d| class.is_none_or(|c| d.name.trim() == c))
            .ok_or_else(|| format!("no matching class in {}", path.display()))?;
        let config = InstantiateConfig {
            sample_rate: RATE,
            max_block_frames: FRAMES,
            layout: None,
            all_output_buses: false,
        };
        format
            .instantiate(descriptor, &config)
            .map_err(|e| e.to_string())
    }

    /// A file-name-safe form of a plug-in name.
    fn file_stem(n: usize, name: &str) -> String {
        let safe: String = name
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        format!("{n}-{safe}")
    }

    /// One tab: its plug-in, its container and its open editor.
    struct Tab {
        stem: String,
        container: Window,
        editor: Box<dyn PluginEditor>,
    }

    pub fn run() -> Result<(), String> {
        let o = options()?;
        std::fs::create_dir_all(&o.out).map_err(|e| e.to_string())?;
        let (w, h) = o.size;
        let top = Window::new(None, w, h);
        let mut controllers: Vec<Box<dyn PluginController>> = Vec::new();
        // Kept (prepared halves stay alive) until the editors close.
        let mut processors = Vec::new();
        let mut tabs: Vec<(usize, Tab)> = Vec::new();
        for (n, (path, class)) in o.modules.iter().enumerate() {
            let instance = match instantiate(path, class.as_deref()) {
                Ok(i) => i,
                Err(e) => {
                    println!("{}: not created: {e}", path.display());
                    continue;
                }
            };
            let mut controller = instance.controller;
            let name = controller.descriptor().name.clone();
            let container = Window::new(Some(&top), w, h);
            let parent = ParentWindow::Win32 {
                hwnd: container.0 as isize,
            };
            let editor = match controller.open_editor_scaled(parent, 1.0) {
                Ok(e) => e,
                Err(e) => {
                    println!("{name}: editor not opened: {e}");
                    continue;
                }
            };
            let (ew, eh) = editor.size();
            container.resize(ew as i32, eh as i32);
            tabs.push((
                controllers.len(),
                Tab {
                    stem: file_stem(n + 1, &name),
                    container,
                    editor,
                },
            ));
            controllers.push(controller);
            processors.push(instance.processor);
        }
        if tabs.is_empty() {
            return Err("no editor opened".to_owned());
        }
        top.show(true);
        let mut order: Vec<usize> = (0..tabs.len()).collect();
        if tabs.len() > 1 {
            // The switch back to the first tab.
            order.push(0);
        }
        for (step, &t) in order.iter().enumerate() {
            for (i, (_, tab)) in tabs.iter().enumerate() {
                tab.container.show(i == t);
            }
            let (ew, eh) = tabs[t].1.editor.size();
            top.resize(ew as i32 + 16, eh as i32 + 39);
            hold(&mut controllers, o.hold);
            let (c, tab) = &tabs[t];
            let back = if step >= tabs.len() { "-back" } else { "" };
            let file = o.out.join(format!("{}{back}.png", tab.stem));
            shoot(controllers[*c].as_mut(), &tab.container, &file);
        }
        for (_, tab) in tabs.drain(..) {
            drop(tab.editor);
            drop(tab.container);
        }
        hold(&mut controllers, Duration::from_millis(200));
        drop(processors);
        drop(controllers);
        drop(top);
        Ok(())
    }
}
