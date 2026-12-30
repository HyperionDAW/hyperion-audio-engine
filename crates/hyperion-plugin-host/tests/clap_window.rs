//! Editor embedding with a real Win32 child window (`examples/hyperion_test_clap_window.rs`).
//!
//! The host side does what an application does: a top-level window with
//! `WS_CLIPCHILDREN` as the container, the editor sized from `native_size()`, and a message pump
//! that dispatches every message through `PluginController::run_shielded`. The windows are shown
//! without activation and destroyed at the end of each test. No third-party plugin is ever loaded.
#![cfg(windows)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "test code: small window sizes"
)]

use std::path::{Path, PathBuf};

use hyperion_plugin_host::{
    ClapFormat, InstantiateConfig, ParentWindow, PluginController, PluginError, PluginFormat,
    PluginInstance,
};
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, GdiFlush, SelectObject, UpdateWindow,
};
use windows_sys::Win32::Storage::Xps::{PW_CLIENTONLY, PrintWindow};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GW_CHILD, GetClientRect,
    GetWindow, IsWindow, MSG, PM_REMOVE, PeekMessageW, PostMessageW, RegisterClassExW,
    SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage, WM_KEYDOWN, WNDCLASSEXW, WS_CLIPCHILDREN,
    WS_OVERLAPPEDWINDOW,
};

const MODULE: &str = "hyperion_test_clap_window";
const RESIZABLE: &str = "HyperION Test CLAP Window";
const FIXED: &str = "HyperION Test CLAP Window Fixed";

#[path = "common/examples.rs"]
#[allow(dead_code, reason = "shared helpers; each test crate uses a subset")]
mod examples;

/// The built fixture library ([`examples::library`]).
fn fixture(name: &str) -> PathBuf {
    examples::library(name)
}

fn instantiate(name: &str) -> PluginInstance {
    let format = ClapFormat::new();
    let list = format.scan(&fixture(MODULE)).unwrap();
    let descriptor = list
        .iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("{name} not in {list:?}"))
        .clone();
    format
        .instantiate(
            &descriptor,
            &InstantiateConfig {
                sample_rate: 48_000.0,
                max_block_frames: 64,
                layout: None,
                all_output_buses: false,
            },
        )
        .unwrap()
}

/// UTF-16, NUL-terminated.
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// The host's container: a top-level window with `WS_CLIPCHILDREN`, shown without activation.
/// Destroyed on drop (which destroys a leaked editor window with it).
struct HostWindow(HWND);

impl HostWindow {
    fn new() -> Self {
        let class = wide("HyperionTestHostWindow");
        // SAFETY: the module handle of the test executable.
        let instance = unsafe { GetModuleHandleW(core::ptr::null()) };
        let desc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(DefWindowProcW),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            // SAFETY: an all-zero `WNDCLASSEXW` is a valid "no extra" value for the rest.
            ..unsafe { core::mem::zeroed() }
        };
        // SAFETY: valid class description; registering twice fails harmlessly (tests share it).
        unsafe { RegisterClassExW(&raw const desc) };
        // SAFETY: a top-level window of the registered class on this thread.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                wide("HyperION plugin-host embedding test").as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                40,
                40,
                1000,
                800,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                instance,
                core::ptr::null(),
            )
        };
        assert!(!hwnd.is_null(), "host window");
        // SAFETY: our window; shown without taking the user's focus.
        unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
        Self(hwnd)
    }

    fn parent(&self) -> ParentWindow {
        ParentWindow::Win32 {
            hwnd: self.0 as isize,
        }
    }

    /// The first child window (the plugin editor).
    fn child(&self) -> HWND {
        // SAFETY: our window.
        let child = unsafe { GetWindow(self.0, GW_CHILD) };
        assert!(!child.is_null(), "the plugin created a child window");
        child
    }
}

impl Drop for HostWindow {
    fn drop(&mut self) {
        // SAFETY: our window, on its thread.
        unsafe { DestroyWindow(self.0) };
    }
}

fn client_size(hwnd: HWND) -> (u32, u32) {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: a live window and a valid out-pointer.
    assert_ne!(unsafe { GetClientRect(hwnd, &raw mut rect) }, 0);
    (
        (rect.right - rect.left) as u32,
        (rect.bottom - rect.top) as u32,
    )
}

/// Dispatches every queued message of this thread inside the plugin's crash shield (the dispatch
/// guard an application installs around messages for editor containers).
fn pump(controller: &mut dyn PluginController) -> Result<(), PluginError> {
    // SAFETY: an all-zero `MSG` is valid output storage.
    let mut msg: MSG = unsafe { core::mem::zeroed() };
    // SAFETY: plain message loop calls on this thread's queue.
    while unsafe { PeekMessageW(&raw mut msg, core::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
        // SAFETY: a message just taken from the queue.
        unsafe { TranslateMessage(&raw const msg) };
        controller.run_shielded(&mut || {
            // SAFETY: as above.
            unsafe { DispatchMessageW(&raw const msg) };
        })?;
    }
    Ok(())
}

/// What the editor recorded (the fixture's state is its log).
fn log(controller: &mut dyn PluginController) -> Vec<String> {
    let state = controller.save_state().unwrap();
    String::from_utf8(state.data)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn editor_is_a_real_child_window_sized_in_physical_pixels() {
    let host = HostWindow::new();
    let mut instance = instantiate(RESIZABLE);
    let controller = instance.controller.as_mut();
    assert!(controller.has_editor());
    let mut editor = controller.open_editor_scaled(host.parent(), 1.5).unwrap();
    let child = host.child();
    // The open leaves its report for the application's open log.
    let report = controller.last_editor_open().expect("an open report");
    assert_eq!(report.size, Some((400, 300)));
    assert!(!report.sandboxed && report.error.is_none(), "{report:?}");
    assert_eq!(report.visible_child, Some(true), "{report:?}");
    assert!(report.total >= report.create + report.attach + report.first_size);

    // CLAP on Windows: scale before parenting, physical pixels in the window system.
    assert_eq!(editor.size(), (400, 300));
    assert_eq!(editor.native_size(), (600, 450));
    assert_eq!(client_size(child), editor.native_size());
    let entries = log(controller);
    let calls: Vec<&str> = entries
        .iter()
        .map(String::as_str)
        .filter(|e| ["create", "scale 1.5", "set_parent", "show"].contains(e))
        .collect();
    assert_eq!(calls, ["create", "scale 1.5", "set_parent", "show"]);

    // Host resize: logical in, physical window.
    assert!(editor.can_resize());
    assert_eq!(editor.set_size(500, 400), (500, 400));
    assert_eq!(editor.native_size(), (750, 600));
    assert_eq!(client_size(child), (750, 600));
    assert!(log(controller).contains(&"size 750 600".to_owned()));

    // Painting, focus and keys reach the plugin's window procedure through the host's pump.
    // SAFETY: the plugin's child window on this thread.
    unsafe {
        UpdateWindow(child);
        SetFocus(child);
        PostMessageW(child, WM_KEYDOWN, usize::from(b'A'), 0);
    }
    pump(controller).unwrap();
    let entries = log(controller);
    for expected in ["paint", "focus", "key 0x41"] {
        assert!(
            entries.iter().any(|e| e == expected),
            "{expected} not in {entries:?}"
        );
    }

    // Closing the editor destroys the child window.
    drop(editor);
    // SAFETY: plain query.
    assert_eq!(unsafe { IsWindow(child) }, 0, "editor window destroyed");
    assert!(log(controller).contains(&"destroy".to_owned()));
    assert!(!controller.is_crashed());
}

#[test]
fn fixed_size_editor_keeps_its_size() {
    let host = HostWindow::new();
    let mut instance = instantiate(FIXED);
    let mut editor = instance
        .controller
        .open_editor_scaled(host.parent(), 1.0)
        .unwrap();
    let child = host.child();
    assert!(!editor.can_resize());
    assert_eq!(editor.native_size(), (400, 300));
    assert_eq!(editor.set_size(500, 400), (400, 300));
    assert_eq!(client_size(child), (400, 300));
}

#[test]
fn fault_in_the_editor_window_procedure_poisons_the_instance() {
    let host = HostWindow::new();
    let mut instance = instantiate(RESIZABLE);
    let controller = instance.controller.as_mut();
    let editor = controller.open_editor_scaled(host.parent(), 1.0).unwrap();
    let child = host.child();
    // Key `X` makes the fixture's window procedure raise an access violation.
    // SAFETY: the plugin's child window on this thread.
    unsafe { PostMessageW(child, WM_KEYDOWN, usize::from(b'X'), 0) };
    let result = pump(controller);
    assert!(
        matches!(result, Err(PluginError::Crashed(ref m)) if m.contains("access violation")),
        "{result:?}"
    );
    assert!(controller.is_crashed());
    // The poisoned editor is leaked on drop; the host window takes the child with it.
    drop(editor);
    drop(host);
}

/// The warm-up builds, attaches, paints and closes the editor once in an off-screen window;
/// the next open is an ordinary one.
#[test]
fn editor_warm_up_runs_off_screen() {
    use hyperion_plugin_host::warmup::{self, WarmUp};

    let mut instance = instantiate(RESIZABLE);
    let controller = instance.controller.as_mut();
    let WarmUp::Done(elapsed) = warmup::warm_up(controller).unwrap() else {
        panic!("warm-up skipped");
    };
    assert!(elapsed < std::time::Duration::from_secs(10));
    let events = log(controller);
    let at = |name: &str| {
        events
            .iter()
            .position(|e| e == name)
            .unwrap_or_else(|| panic!("{name} not in {events:?}"))
    };
    assert!(at("create") < at("set_parent"));
    assert!(at("set_parent") < at("paint"), "painted while attached");
    assert!(at("paint") < at("destroy"));
    assert!(!controller.is_crashed());

    let host = HostWindow::new();
    let editor = controller.open_editor(host.parent()).unwrap();
    assert_eq!(editor.native_size(), (400, 300));
    drop(editor);

    let mut fixed = instantiate(FIXED);
    assert!(matches!(
        warmup::warm_up(fixed.controller.as_mut()).unwrap(),
        WarmUp::Done(_)
    ));
}

/// The client area of `hwnd` as straight RGBA8 rows, top to bottom. `PrintWindow` makes the
/// window paint into a memory bitmap, so nothing has to be visible (the tests run on the hidden
/// desktop) and nothing else on the desktop can end up in the picture.
fn capture(controller: &mut dyn PluginController, hwnd: HWND) -> (u32, u32, Vec<u8>) {
    let (width, height) = client_size(hwnd);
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
    // SAFETY: a memory DC and a 32-bit DIB section of the client size; both are released below.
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
    assert!(!dc.is_null() && !bitmap.is_null() && !bits.is_null());
    // SAFETY: our DC and bitmap.
    let previous = unsafe { SelectObject(dc, bitmap) };
    let mut printed = 0;
    controller
        .run_shielded(&mut || {
            // SAFETY: a live window of this thread painting into our memory DC.
            printed = unsafe { PrintWindow(hwnd, dc, PW_CLIENTONLY) };
        })
        .unwrap();
    assert_ne!(printed, 0, "PrintWindow");
    // SAFETY: GDI has finished drawing after the flush; the section holds width * height BGRX
    // pixels until the bitmap is deleted.
    let bgrx = unsafe {
        GdiFlush();
        std::slice::from_raw_parts(bits.cast::<u8>(), (width * height * 4) as usize)
    };
    let rgba = bgrx
        .chunks_exact(4)
        .flat_map(|p| [p[2], p[1], p[0], 255])
        .collect();
    // SAFETY: restores the DC and frees what was created above.
    unsafe {
        SelectObject(dc, previous);
        DeleteObject(bitmap);
        DeleteDC(dc);
    }
    (width, height, rgba)
}

/// The golden image of the fixture editor at 400 x 300 (`tests/golden/`).
fn golden_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("golden")
        .join("clap_window_editor.png")
}

fn read_png(path: &Path) -> (u32, u32, Vec<u8>) {
    let file = std::fs::File::open(path).unwrap_or_else(|e| {
        panic!(
            "{}: {e} (set HYPERION_UPDATE_GOLDEN=1 to write it)",
            path.display()
        )
    });
    let mut reader = png::Decoder::new(std::io::BufReader::new(file))
        .read_info()
        .unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let frame = reader.next_frame(&mut pixels).unwrap();
    assert_eq!(
        (frame.color_type, frame.bit_depth),
        (png::ColorType::Rgba, png::BitDepth::Eight)
    );
    pixels.truncate(frame.buffer_size());
    (frame.width, frame.height, pixels)
}

fn write_png(path: &Path, width: u32, height: u32, rgba: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    let mut encoder = png::Encoder::new(file, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(rgba).unwrap();
    writer.finish().unwrap();
}

/// How far two pictures of the same size are apart.
#[derive(Clone, Copy, Debug, Default)]
struct Diff {
    /// Largest difference of one channel (0-255), alpha included.
    max_channel: u8,
    /// Mean CIEDE2000 colour difference over all pixels, both composited over white.
    mean_de2000: f64,
}

impl Diff {
    /// The tolerance of the golden image: 8 levels per channel and a mean CIEDE2000 of 2.
    fn within_tolerance(&self) -> bool {
        self.max_channel <= 8 && self.mean_de2000 <= 2.0
    }
}

/// Compares two straight-alpha RGBA8 pictures.
fn compare_rgba(a: &[u8], b: &[u8]) -> Diff {
    assert_eq!(a.len(), b.len());
    let mut diff = Diff::default();
    let mut sum = 0.0;
    for (pa, pb) in a.chunks_exact(4).zip(b.chunks_exact(4)) {
        let channel = pa.iter().zip(pb).map(|(x, y)| x.abs_diff(*y)).max();
        diff.max_channel = diff.max_channel.max(channel.unwrap_or(0));
        if pa != pb {
            sum += de2000(lab(over_white(pa)), lab(over_white(pb)));
        }
    }
    diff.mean_de2000 = sum / (a.len() / 4) as f64;
    diff
}

fn over_white(p: &[u8]) -> [f64; 3] {
    let a = f64::from(p[3]) / 255.0;
    [0, 1, 2].map(|i| (f64::from(p[i]) / 255.0) * a + (1.0 - a))
}

fn to_linear(c: f64) -> f64 {
    if c <= 0.040_45 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// sRGB (0-1) to CIE L*a*b* (D65).
fn lab(rgb: [f64; 3]) -> [f64; 3] {
    let [r, g, b] = rgb.map(to_linear);
    let x = (0.412_456_4 * r + 0.357_576_1 * g + 0.180_437_5 * b) / 0.950_47;
    let y = 0.212_672_9 * r + 0.715_152_2 * g + 0.072_175 * b;
    let z = (0.019_333_9 * r + 0.119_192 * g + 0.950_304_1 * b) / 1.088_83;
    let f = |t: f64| {
        if t > 216.0 / 24_389.0 {
            t.cbrt()
        } else {
            (24_389.0 / 27.0 * t + 16.0) / 116.0
        }
    };
    let (fx, fy, fz) = (f(x), f(y), f(z));
    [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
}

/// CIEDE2000 colour difference (Sharma, Wu, Dalal 2005 formulation).
#[allow(clippy::many_single_char_names, reason = "standard formula symbols")]
fn de2000(l1: [f64; 3], l2: [f64; 3]) -> f64 {
    use std::f64::consts::PI;
    let deg = |r: f64| r * 180.0 / PI;
    let rad = |d: f64| d * PI / 180.0;
    let [ll1, a1, b1] = l1;
    let [ll2, a2, b2] = l2;
    let c1 = a1.hypot(b1);
    let c2 = a2.hypot(b2);
    let cm = (c1 + c2) / 2.0;
    let g = 0.5 * (1.0 - (cm.powi(7) / (cm.powi(7) + 25f64.powi(7))).sqrt());
    let a1p = a1 * (1.0 + g);
    let a2p = a2 * (1.0 + g);
    let c1p = a1p.hypot(b1);
    let c2p = a2p.hypot(b2);
    let hp = |b: f64, a: f64| {
        if a == 0.0 && b == 0.0 {
            0.0
        } else {
            let h = deg(b.atan2(a));
            if h < 0.0 { h + 360.0 } else { h }
        }
    };
    let h1p = hp(b1, a1p);
    let h2p = hp(b2, a2p);
    let dl = ll2 - ll1;
    let dc = c2p - c1p;
    let dhp = if c1p * c2p == 0.0 {
        0.0
    } else if (h2p - h1p).abs() <= 180.0 {
        h2p - h1p
    } else if h2p - h1p > 180.0 {
        h2p - h1p - 360.0
    } else {
        h2p - h1p + 360.0
    };
    let dh = 2.0 * (c1p * c2p).sqrt() * (rad(dhp) / 2.0).sin();
    let lm = (ll1 + ll2) / 2.0;
    let cmp = (c1p + c2p) / 2.0;
    let hm = if c1p * c2p == 0.0 {
        h1p + h2p
    } else if (h1p - h2p).abs() <= 180.0 {
        (h1p + h2p) / 2.0
    } else if h1p + h2p < 360.0 {
        (h1p + h2p + 360.0) / 2.0
    } else {
        (h1p + h2p - 360.0) / 2.0
    };
    let t = 1.0 - 0.17 * (rad(hm - 30.0)).cos()
        + 0.24 * (rad(2.0 * hm)).cos()
        + 0.32 * (rad(3.0 * hm + 6.0)).cos()
        - 0.20 * (rad(4.0 * hm - 63.0)).cos();
    let dtheta = 30.0 * (-((hm - 275.0) / 25.0).powi(2)).exp();
    let rc = 2.0 * (cmp.powi(7) / (cmp.powi(7) + 25f64.powi(7))).sqrt();
    let sl = 1.0 + 0.015 * (lm - 50.0).powi(2) / (20.0 + (lm - 50.0).powi(2)).sqrt();
    let sc = 1.0 + 0.045 * cmp;
    let sh = 1.0 + 0.015 * cmp * t;
    let rt = -(rad(2.0 * dtheta)).sin() * rc;
    ((dl / sl).powi(2) + (dc / sc).powi(2) + (dh / sh).powi(2) + rt * (dc / sc) * (dh / sh)).sqrt()
}

/// As in 1.x: the editor of our own fixture, captured
/// off screen, matches the golden image within the tolerance. Only fixture
/// plug-ins; `HYPERION_UPDATE_GOLDEN=1` rewrites the golden image instead of comparing.
#[test]
fn editor_picture_matches_the_golden_image() {
    let host = HostWindow::new();
    let mut instance = instantiate(FIXED);
    let controller = instance.controller.as_mut();
    let editor = controller.open_editor_scaled(host.parent(), 1.0).unwrap();
    let child = host.child();
    pump(controller).unwrap();
    let (width, height, picture) = capture(controller, child);
    assert_eq!((width, height), (400, 300));
    assert!(log(controller).contains(&"paint".to_owned()));

    // The capture is the fixture's picture, not a blank or foreign surface: background in the
    // top right, the dark block top left, the light bar along the bottom.
    let pixel = |x: u32, y: u32| {
        let at = ((y * width + x) * 4) as usize;
        [picture[at], picture[at + 1], picture[at + 2]]
    };
    assert_eq!(pixel(390, 10), [0x40, 0xA0, 0x60]);
    assert_eq!(pixel(10, 10), [0x20, 0x30, 0x40]);
    assert_eq!(pixel(200, 290), [0xE0, 0xE0, 0xE0]);

    let path = golden_path();
    if std::env::var_os("HYPERION_UPDATE_GOLDEN").is_some() {
        write_png(&path, width, height, &picture);
    }
    let (golden_width, golden_height, golden) = read_png(&path);
    assert_eq!((golden_width, golden_height), (width, height));
    let diff = compare_rgba(&picture, &golden);
    assert!(diff.within_tolerance(), "{diff:?}");

    // The comparison bites: the same picture upside down is rejected.
    let flipped: Vec<u8> = picture
        .chunks_exact((width * 4) as usize)
        .rev()
        .flatten()
        .copied()
        .collect();
    let diff = compare_rgba(&flipped, &golden);
    assert!(!diff.within_tolerance(), "{diff:?}");

    drop(editor);
    assert!(!controller.is_crashed());
}
