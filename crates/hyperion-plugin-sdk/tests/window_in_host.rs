//! The window example (`examples/hyperion_sdk_window.rs`) in a real Windows window of the engine's
//! VST3 host: open at a scale, resize, drag, keys, meter, redraw, close. The host window is shown without
//! taking the focus and destroyed at the end of each test. Build the example first:
//! `cargo build -p hyperion-plugin-sdk --examples`.
#![cfg(windows)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    reason = "test code: small window sizes"
)]

mod common;

use std::cell::RefCell;
use std::rc::Rc;

use hyperion_core::{
    AudioBuffer, AudioViewMut, EventBuffer, ParamId, PrepareInfo, ProcessContext, ProcessMode,
    TransportInfo,
};
use hyperion_plugin_host::{
    EditorKey, HostEvent, InstantiateConfig, KeyAnswer, OfferedKey, ParentWindow, PluginController,
    PluginFormat, PluginInstance, Vst3Format,
};
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, GdiFlush, SelectObject,
};
use windows_sys::Win32::Storage::Xps::{PW_CLIENTONLY, PrintWindow};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GW_CHILD, GetClientRect, GetWindow, IsWindow,
    RegisterClassExW, SW_SHOWNOACTIVATE, SendMessageW, ShowWindow, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_TIMER, WNDCLASSEXW, WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW,
};

fn instantiate() -> PluginInstance {
    let format = Vst3Format::new();
    let list = format
        .scan(&common::module_named("hyperion_sdk_window"))
        .unwrap();
    format
        .instantiate(
            &list[0],
            &InstantiateConfig {
                sample_rate: 48_000.0,
                max_block_frames: 64,
                layout: None,
                all_output_buses: false,
            },
        )
        .unwrap()
}

/// UTF-16 with a NUL at the end.
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// The window of the host that the plug-in window goes into.
struct HostWindow(HWND);

impl HostWindow {
    fn new() -> Self {
        let class = wide("HyperionSdkTestHostWindow");
        // SAFETY: the module handle of the test program.
        let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
        let description = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(DefWindowProcW),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            // SAFETY: an all-zero `WNDCLASSEXW` is a valid "nothing extra" for the rest.
            ..unsafe { std::mem::zeroed() }
        };
        // SAFETY: a complete class description; a second registration fails without harm (the
        // tests share the class).
        unsafe { RegisterClassExW(&raw const description) };
        // SAFETY: a top-level window of the class registered above, on this thread.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                wide("Hyperion SDK window test").as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                40,
                40,
                1000,
                400,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            )
        };
        assert!(!hwnd.is_null(), "host window");
        // SAFETY: our window, shown without taking the focus.
        unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
        Self(hwnd)
    }

    fn parent(&self) -> ParentWindow {
        ParentWindow::Win32 {
            hwnd: self.0 as isize,
        }
    }

    /// The window of the plug-in; null when there is none.
    fn child(&self) -> HWND {
        // SAFETY: our window.
        unsafe { GetWindow(self.0, GW_CHILD) }
    }
}

impl Drop for HostWindow {
    fn drop(&mut self) {
        // SAFETY: our window, on its thread.
        unsafe { DestroyWindow(self.0) };
    }
}

fn client_size(hwnd: HWND) -> (u32, u32) {
    let mut area = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: a live window and a valid out-pointer.
    assert_ne!(unsafe { GetClientRect(hwnd, &raw mut area) }, 0);
    (area.right as u32, area.bottom as u32)
}

/// Sends one mouse message to the plug-in window, inside the crash shield as a host does.
fn mouse(controller: &mut dyn PluginController, hwnd: HWND, message: u32, x: i32) {
    let position = (10 << 16) | (x as isize & 0xFFFF);
    controller
        .run_shielded(&mut || {
            // SAFETY: a live window of this thread; mouse messages carry no pointers.
            unsafe { SendMessageW(hwnd, message, 0, position) };
        })
        .unwrap();
}

/// One row of the window as `0x00RRGGBB` pixels. The window draws into a bitmap in memory, so
/// nothing else on the desktop can end up in the picture.
fn row(controller: &mut dyn PluginController, hwnd: HWND, y: u32) -> Vec<u32> {
    let (width, height) = client_size(hwnd);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            // Negative: rows run from top to bottom.
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            // SAFETY: an all-zero header is a valid "defaults" for the rest.
            ..unsafe { std::mem::zeroed() }
        },
        // SAFETY: a 32-bit bitmap has no colour table.
        bmiColors: unsafe { std::mem::zeroed() },
    };
    let mut bits = std::ptr::null_mut();
    // SAFETY: a memory device context and a bitmap of the client size, both released below.
    let (dc, bitmap) = unsafe {
        let dc = CreateCompatibleDC(std::ptr::null_mut());
        let bitmap = CreateDIBSection(
            dc,
            &raw const info,
            DIB_RGB_COLORS,
            &raw mut bits,
            std::ptr::null_mut(),
            0,
        );
        (dc, bitmap)
    };
    assert!(!dc.is_null() && !bitmap.is_null() && !bits.is_null());
    // SAFETY: the device context and bitmap from above.
    let previous = unsafe { SelectObject(dc, bitmap) };
    controller
        .run_shielded(&mut || {
            // SAFETY: a live window of this thread that draws into our device context.
            assert_ne!(unsafe { PrintWindow(hwnd, dc, PW_CLIENTONLY) }, 0);
        })
        .unwrap();
    // SAFETY: drawing has ended after the flush; the bitmap holds width * height pixels until it
    // is deleted.
    let pixels = unsafe {
        GdiFlush();
        std::slice::from_raw_parts(bits.cast::<u32>(), (width * height) as usize)
    };
    let first = (y * width) as usize;
    let line = pixels[first..first + width as usize]
        .iter()
        .map(|p| p & 0x00FF_FFFF)
        .collect();
    // SAFETY: puts the old bitmap back and frees what was made above.
    unsafe {
        SelectObject(dc, previous);
        DeleteObject(bitmap);
        DeleteDC(dc);
    }
    line
}

fn gain_id(controller: &dyn PluginController) -> ParamId {
    controller
        .params()
        .iter()
        .find(|p| p.name == "Gain")
        .expect("the gain parameter")
        .id
}

#[test]
fn the_window_follows_the_scale_and_the_size_of_the_host() {
    let host = HostWindow::new();
    let mut instance = instantiate();
    let controller = instance.controller.as_mut();
    assert!(controller.has_editor());
    let mut editor = controller.open_editor_scaled(host.parent(), 1.5).unwrap();
    let child = host.child();
    assert!(!child.is_null(), "the plug-in made a window");
    assert_eq!(editor.size(), (320, 80));
    assert_eq!(editor.native_size(), (480, 120));
    assert_eq!(client_size(child), (480, 120));

    assert!(editor.can_resize());
    assert_eq!(editor.set_size(400, 100), (400, 100));
    assert_eq!(client_size(child), (600, 150));
    // Smaller than the plug-in allows: it answers with its smallest size.
    assert_eq!(editor.set_size(10, 10), (160, 40));
    assert_eq!(client_size(child), (240, 60));

    // The user moves the window to another monitor.
    editor.set_scale(2.0);
    assert_eq!(editor.native_size(), (320, 80));
    assert_eq!(client_size(child), (320, 80));

    drop(editor);
    // SAFETY: a plain query.
    assert_eq!(unsafe { IsWindow(child) }, 0, "the window is gone");
    assert!(!controller.is_crashed());
}

#[test]
fn a_drag_in_the_window_is_one_edit_of_the_parameter() {
    let host = HostWindow::new();
    let mut instance = instantiate();
    let events = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&events);
    instance
        .controller
        .set_host_event_handler(Box::new(move |e| sink.borrow_mut().push(e)));
    let controller = instance.controller.as_mut();
    let gain = gain_id(controller);
    let editor = controller.open_editor_scaled(host.parent(), 1.0).unwrap();
    let child = host.child();

    mouse(controller, child, WM_LBUTTONDOWN, 80);
    assert!((controller.param_value(gain) - 0.25).abs() < 1e-9);
    mouse(controller, child, WM_MOUSEMOVE, 160);
    // Out of the window to the left.
    mouse(controller, child, WM_MOUSEMOVE, -20);
    mouse(controller, child, WM_MOUSEMOVE, 240);
    mouse(controller, child, WM_LBUTTONUP, 240);
    // The button is up: this one does nothing.
    mouse(controller, child, WM_MOUSEMOVE, 20);
    controller.idle();
    assert!((controller.param_value(gain) - 0.75).abs() < 1e-9);

    let events = events.borrow();
    let edits: Vec<&HostEvent> = events
        .iter()
        .filter(|e| {
            matches!(
                e,
                HostEvent::GestureBegin(_) | HostEvent::ParamChanged(..) | HostEvent::GestureEnd(_)
            )
        })
        .collect();
    assert!(
        matches!(edits.first(), Some(HostEvent::GestureBegin(id)) if *id == gain),
        "{edits:?}"
    );
    assert!(
        matches!(edits.last(), Some(HostEvent::GestureEnd(id)) if *id == gain),
        "{edits:?}"
    );
    let gestures = edits
        .iter()
        .filter(|e| !matches!(e, HostEvent::ParamChanged(..)))
        .count();
    assert_eq!(gestures, 2, "{edits:?}");
    assert!(
        matches!(edits[edits.len() - 2], HostEvent::ParamChanged(id, v) if *id == gain && (v - 0.75).abs() < 1e-9),
        "{edits:?}"
    );

    // The bar ends where the pointer was (the top row holds no text).
    let line = row(controller, child, 2);
    assert_eq!(line.len(), 320);
    assert_eq!((line[0], line[238]), (0x003C_8AC8, 0x003C_8AC8));
    assert_eq!((line[242], line[319]), (0x0026_2A30, 0x0026_2A30));
    drop(editor);
    assert!(!controller.is_crashed());
}

#[test]
fn the_window_opens_again_and_closes_during_a_drag() {
    let host = HostWindow::new();
    let mut instance = instantiate();
    let controller = instance.controller.as_mut();
    let gain = gain_id(controller);
    for x in [80, 160, 240] {
        let editor = controller.open_editor_scaled(host.parent(), 1.0).unwrap();
        let child = host.child();
        mouse(controller, child, WM_LBUTTONDOWN, x);
        drop(editor);
        assert!(host.child().is_null());
        // The value stays with the plug-in, not with the window.
        assert!((controller.param_value(gain) - f64::from(x) / 320.0).abs() < 1e-9);
    }
    // The host destroys its window while the plug-in window is still open.
    let editor = controller.open_editor_scaled(host.parent(), 1.0).unwrap();
    drop(host);
    drop(editor);
    assert!(!controller.is_crashed());
}

#[test]
fn the_arrow_keys_turn_the_gain_and_other_keys_stay_with_the_host() {
    let host = HostWindow::new();
    let mut instance = instantiate();
    let controller = instance.controller.as_mut();
    let gain = gain_id(controller);
    let mut editor = controller.open_editor_scaled(host.parent(), 1.0).unwrap();
    let mut press = |key| {
        editor.offer_key(OfferedKey {
            key: Some(key),
            ..OfferedKey::default()
        })
    };
    let before = controller.param_value(gain);
    assert_eq!(press(EditorKey::Down), KeyAnswer::Consumed);
    assert_eq!(press(EditorKey::Down), KeyAnswer::Consumed);
    assert_eq!(press(EditorKey::Up), KeyAnswer::Consumed);
    assert_eq!(press(EditorKey::Space), KeyAnswer::NotConsumed);
    // 1 dB of a range of 72.
    let after = controller.param_value(gain);
    assert!(
        (before - after - 1.0 / 72.0).abs() < 1e-9,
        "{before} {after}"
    );
}

#[test]
fn the_meter_shows_what_the_plug_in_plays_and_falls_back() {
    let host = HostWindow::new();
    let mut instance = instantiate();
    let layout = instance.controller.descriptor().layout.clone();
    instance
        .processor
        .prepare(&PrepareInfo {
            sample_rate: 48_000.0,
            max_block_frames: 64,
            mode: ProcessMode::Realtime,
            layout: layout.clone(),
        })
        .unwrap();
    let editor = instance
        .controller
        .open_editor_scaled(host.parent(), 1.0)
        .unwrap();
    let child = host.child();

    let mut main = AudioBuffer::new(layout.main_channels(), 64);
    let mut events_out = EventBuffer::with_capacity(16);
    // The loudest block counts, not the last one.
    for level in [0.5, 0.25] {
        main.view_mut().fill(level);
        let mut aux_out: Vec<AudioViewMut<'_>> = Vec::new();
        instance.processor.process(&mut ProcessContext {
            frames: 64,
            main: main.view_mut(),
            aux_inputs: &[],
            aux_outputs: &mut aux_out,
            events_in: &[],
            events_out: &mut events_out,
            sysex_in: &[],
            transport: &TransportInfo::default(),
        });
    }
    let controller = instance.controller.as_mut();
    // The strip is 8 rows high at the bottom; lit points are where the meter colour is.
    let lit = |controller: &mut dyn PluginController| {
        mouse(controller, child, WM_TIMER, 0);
        let line = row(controller, child, 78);
        line.iter().filter(|p| **p == 0x0078_C850).count()
    };
    assert_eq!(lit(controller), 160, "0.5 of 320 points");
    assert_eq!(lit(controller), 128, "it falls slowly");
    for _ in 0..60 {
        lit(controller);
    }
    assert_eq!(lit(controller), 0);
    drop(editor);
    assert!(!controller.is_crashed());
}
