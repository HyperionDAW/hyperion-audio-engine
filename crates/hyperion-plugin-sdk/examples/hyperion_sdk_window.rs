//! An effect with its own window: "SDK Window", a gain with one large slider and a level meter
//! below it. The window is a plain Windows child window drawn with GDI, so the example shows the
//! whole job without a drawing library: open, draw, drag, take keys, show live signals, follow the
//! host's size and scale, close.
//!
//! On macOS and Linux the plug-in has no window here; the host shows its own controls.
#![allow(
    clippy::cast_possible_truncation,
    reason = "f64 parameter values to f32 samples"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use hyperion_plugin_sdk::{
    Editor, Layout, Monitor, ParamInfo, Plugin, PluginInfo, ProcessContext, Setup, class_id,
    export_vst3,
};

const GAIN: usize = 0;
const MIN_DB: f64 = -60.0;
const MAX_DB: f64 = 12.0;

/// The highest output level since the window looked last, as the bits of an `f32`. Bits of
/// numbers from 0 up have the order of the numbers, so the atomic maximum works on them.
#[derive(Debug, Default)]
struct Peak(AtomicU32);

impl Peak {
    /// Audio thread: no lock, no allocation.
    fn add(&self, level: f32) {
        self.0.fetch_max(level.to_bits(), Ordering::Relaxed);
    }

    /// The window: the peak so far; the next one starts at 0.
    #[cfg(windows)]
    fn take(&self) -> f32 {
        f32::from_bits(self.0.swap(0, Ordering::Relaxed))
    }
}

/// The effect.
#[derive(Debug)]
pub struct WindowGain {
    peak: Arc<Peak>,
    /// Shows `peak` to the window.
    monitor: Monitor,
}

impl Plugin for WindowGain {
    const INFO: PluginInfo = PluginInfo::effect(
        "SDK Window",
        class_id(0x48595053, 0x444B5749, 0x4E440001, 0x00000004),
    )
    .vendor("Hyperion SDK Examples")
    .url("https://example.invalid/hyperion-sdk")
    .email("sdk@example.invalid");

    fn new() -> Self {
        let peak = Arc::new(Peak::default());
        let monitor = Monitor::new();
        monitor.set(Some(peak.clone()));
        Self { peak, monitor }
    }

    fn params() -> Vec<ParamInfo> {
        vec![
            ParamInfo::continuous("gain", "Gain", MIN_DB, MAX_DB, 0.0)
                .unit("dB")
                .decimals(1),
        ]
    }

    fn prepare(&mut self, _setup: &Setup, _layout: &Layout) {}

    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        let db = ctx.param(GAIN).value();
        let gain = if db <= MIN_DB {
            0.0
        } else {
            10f64.powf(db / 20.0) as f32
        };
        let mut peak = 0f32;
        for channel in ctx.channels_mut() {
            for s in channel {
                *s *= gain;
                peak = peak.max(s.abs());
            }
        }
        self.peak.add(peak);
    }

    fn monitor(&self) -> Option<Monitor> {
        Some(self.monitor.clone())
    }

    fn editor() -> Option<Box<dyn Editor>> {
        #[cfg(windows)]
        {
            Some(Box::new(windows::Slider::new()))
        }
        #[cfg(not(windows))]
        {
            None
        }
    }
}

export_vst3!(WindowGain);

/// The window.
///
/// The window procedure and the plug-in host share one [`State`] behind an `Rc`; the window keeps
/// its own reference in its user data. Everything runs on the thread that made the window.
#[cfg(windows)]
mod windows {
    use std::cell::{Cell, RefCell};
    use std::ptr::{null, null_mut};
    use std::rc::Rc;

    use hyperion_plugin_sdk::{Editor, EditorHost, KeyPress, OpenFailed, ParentWindow, Size};
    use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        BeginPaint, CreateSolidBrush, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DeleteObject,
        DrawTextW, EndPaint, FillRect, HDC, InvalidateRect, PAINTSTRUCT, SetBkMode, SetTextColor,
        TRANSPARENT,
    };
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
        GetModuleHandleExW,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_USERDATA,
        GetClientRect, GetWindowLongPtrW, IDC_ARROW, LoadCursorW, RegisterClassExW, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOZORDER, SetTimer, SetWindowLongPtrW, SetWindowPos, UnregisterClassW,
        WM_CAPTURECHANGED, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCCREATE,
        WM_NCDESTROY, WM_PAINT, WM_TIMER, WNDCLASSEXW, WS_CHILD, WS_VISIBLE,
    };

    use super::{GAIN, MAX_DB, MIN_DB, Peak};

    /// The size at 100 % scale.
    const DESIGN: Size = Size::new(320, 80);
    const SMALLEST: Size = Size::new(160, 40);
    /// Colours are `0x00BBGGRR`.
    const BACKGROUND: u32 = 0x0030_2A26;
    const BAR: u32 = 0x00C8_8A3C;
    const METER: u32 = 0x0050_C878;
    const TEXT: u32 = 0x00FF_FFFF;
    /// The numbers of the arrow keys ([`KeyPress::code`]).
    const UP: i16 = 12;
    const DOWN: i16 = 14;

    /// What the window procedure needs.
    struct State {
        host: EditorHost,
        dragging: Cell<bool>,
        /// The text on the screen: the timer redraws when the host changed the value.
        shown: RefCell<String>,
        /// The level on the screen, 0 to 1.
        level: Cell<f32>,
    }

    /// The open window and its class.
    struct Window {
        hwnd: HWND,
        class: Vec<u16>,
        module: HINSTANCE,
        state: Rc<State>,
    }

    pub struct Slider {
        size: Size,
        scale: f64,
        window: Option<Window>,
    }

    impl Slider {
        pub fn new() -> Self {
            Self {
                size: DESIGN,
                scale: 1.0,
                window: None,
            }
        }
    }

    impl Editor for Slider {
        fn size(&self) -> Size {
            self.size
        }

        fn open(&mut self, parent: ParentWindow, host: EditorHost) -> Result<(), OpenFailed> {
            let ParentWindow::Win32 { hwnd: parent, .. } = parent else {
                return Err(OpenFailed);
            };
            let state = Rc::new(State {
                host,
                dragging: Cell::new(false),
                shown: RefCell::new(String::new()),
                level: Cell::new(0.0),
            });
            self.window = Some(Window::open(parent, self.size, state).ok_or(OpenFailed)?);
            Ok(())
        }

        fn close(&mut self) {
            self.window = None;
        }

        fn resizable(&self) -> bool {
            true
        }

        fn constrain(&self, size: Size) -> Size {
            let least = SMALLEST.scaled(self.scale);
            Size::new(size.width.max(least.width), size.height.max(least.height))
        }

        fn set_size(&mut self, size: Size) {
            self.size = size;
            if let Some(window) = &self.window {
                window.resize(size);
            }
        }

        fn set_scale(&mut self, scale: f64) {
            // The host is asked for the new size, and `set_size` then resizes the window.
            self.size = self.size.scaled(scale / self.scale);
            self.scale = scale;
        }

        /// The up and down arrows turn the gain by 1 dB.
        fn key(&mut self, key: KeyPress) -> bool {
            let step = match key.code {
                UP => 1.0,
                DOWN => -1.0,
                _ => return false,
            };
            let Some(window) = &self.window else {
                return false;
            };
            let host = &window.state.host;
            host.begin_edit(GAIN);
            host.set_value(GAIN, host.value(GAIN) + step);
            host.end_edit(GAIN);
            window.state.redraw_if_changed(window.hwnd);
            true
        }
    }

    impl Window {
        fn open(parent: HWND, size: Size, state: Rc<State>) -> Option<Self> {
            let module = this_module()?;
            // Two builds of a plug-in can be loaded at once: the address of the state makes the
            // class name unique.
            let class: Vec<u16> = format!("hyperion_sdk_window_{:p}", Rc::as_ptr(&state))
                .encode_utf16()
                .chain(Some(0))
                .collect();
            let description = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(window_procedure),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: module,
                hIcon: null_mut(),
                // SAFETY: a system cursor; no module handle is needed.
                hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: class.as_ptr(),
                hIconSm: null_mut(),
            };
            // SAFETY: a complete class description; `class` outlives the class (it is
            // unregistered before the text is dropped).
            if unsafe { RegisterClassExW(&raw const description) } == 0 {
                return None;
            }
            // SAFETY: the class registered above, the parent window of the host, and a pointer to
            // `state`, which `WM_NCCREATE` reads during this call.
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    class.as_ptr(),
                    null(),
                    WS_CHILD | WS_VISIBLE,
                    0,
                    0,
                    side(size.width),
                    side(size.height),
                    parent,
                    null_mut(),
                    module,
                    Rc::as_ptr(&state).cast(),
                )
            };
            if hwnd.is_null() {
                // SAFETY: our class, without a window.
                unsafe { UnregisterClassW(class.as_ptr(), module) };
                return None;
            }
            // SAFETY: our window; the timer ends with it.
            unsafe { SetTimer(hwnd, 1, 33, None) };
            Some(Self {
                hwnd,
                class,
                module,
                state,
            })
        }

        fn resize(&self, size: Size) {
            // SAFETY: our window.
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    null_mut(),
                    0,
                    0,
                    side(size.width),
                    side(size.height),
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                InvalidateRect(self.hwnd, null(), 0);
            }
        }
    }

    impl Drop for Window {
        fn drop(&mut self) {
            self.state.end_drag();
            // SAFETY: our window and class; the host may have destroyed the window with its
            // parent already, then the first call only fails.
            unsafe {
                DestroyWindow(self.hwnd);
                UnregisterClassW(self.class.as_ptr(), self.module);
            }
        }
    }

    impl State {
        fn drag_to(&self, hwnd: HWND, x: i32) {
            let width = f64::from(client(hwnd).right.max(1));
            let part = (f64::from(x) / width).clamp(0.0, 1.0);
            self.host.set_value(GAIN, MIN_DB + part * (MAX_DB - MIN_DB));
            self.redraw_if_changed(hwnd);
        }

        fn end_drag(&self) {
            if self.dragging.replace(false) {
                self.host.end_edit(GAIN);
            }
        }

        fn redraw_if_changed(&self, hwnd: HWND) {
            if *self.shown.borrow() != self.host.text(GAIN) {
                // SAFETY: our window; null is the whole client area.
                unsafe { InvalidateRect(hwnd, null(), 0) };
            }
        }

        /// Takes the new peak. The meter rises at once and falls slowly.
        fn read_level(&self, hwnd: HWND) {
            let peak = self.host.monitor::<Peak>().map_or(0.0, |p| p.take());
            let before = self.level.get();
            let falling = if before < 0.001 { 0.0 } else { before * 0.8 };
            let now = peak.clamp(falling, 1.0);
            self.level.set(now);
            if now.to_bits() != before.to_bits() {
                // SAFETY: our window; null is the whole client area.
                unsafe { InvalidateRect(hwnd, null(), 0) };
            }
        }

        fn draw(&self, hwnd: HWND, dc: HDC) {
            let window = client(hwnd);
            // The lowest tenth is the meter.
            let floor = window.bottom - window.bottom / 10;
            let edge = (f64::from(window.right) * f64::from(self.level.get())).round() as i32;
            let strip = RECT {
                top: floor,
                ..window
            };
            fill(
                dc,
                &RECT {
                    right: edge,
                    ..strip
                },
                METER,
            );
            fill(
                dc,
                &RECT {
                    left: edge,
                    ..strip
                },
                BACKGROUND,
            );

            let area = RECT {
                bottom: floor,
                ..window
            };
            let part = (self.host.value(GAIN) - MIN_DB) / (MAX_DB - MIN_DB);
            let edge = (f64::from(area.right) * part).round() as i32;
            fill(
                dc,
                &RECT {
                    right: edge,
                    ..area
                },
                BAR,
            );
            fill(dc, &RECT { left: edge, ..area }, BACKGROUND);
            let text = self.host.text(GAIN);
            let mut units: Vec<u16> = text.encode_utf16().collect();
            let mut area = area;
            // SAFETY: the device context of this paint call; `units` and `area` outlive it.
            unsafe {
                SetBkMode(dc, TRANSPARENT as i32);
                SetTextColor(dc, TEXT);
                DrawTextW(
                    dc,
                    units.as_mut_ptr(),
                    units.len() as i32,
                    &raw mut area,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
            }
            self.shown.replace(text);
        }
    }

    fn side(n: u32) -> i32 {
        i32::try_from(n).unwrap_or(i32::MAX)
    }

    fn client(hwnd: HWND) -> RECT {
        let mut area = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: our window and a valid out-pointer.
        unsafe { GetClientRect(hwnd, &raw mut area) };
        area
    }

    fn fill(dc: HDC, area: &RECT, colour: u32) {
        // SAFETY: the brush is made here and deleted after its only use.
        unsafe {
            let brush = CreateSolidBrush(colour);
            FillRect(dc, &raw const *area, brush);
            DeleteObject(brush);
        }
    }

    /// The module this code is in (the plug-in, not the host).
    fn this_module() -> Option<HINSTANCE> {
        /// Lives in the module, so its address finds it.
        static HERE: u8 = 0;
        let mut module = null_mut();
        // SAFETY: with these flags the second argument is any address inside the module.
        let found = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                    | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                (&raw const HERE).cast(),
                &raw mut module,
            )
        };
        (found != 0).then_some(module)
    }

    unsafe extern "system" fn window_procedure(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: `lparam` of `WM_NCCREATE` is the creation data; its pointer is the `State` that
        // `Window::open` holds. The reference added here belongs to the window until
        // `WM_NCDESTROY`.
        unsafe {
            if message == WM_NCCREATE {
                let state = (*(lparam as *const CREATESTRUCTW))
                    .lpCreateParams
                    .cast::<State>()
                    .cast_const();
                Rc::increment_strong_count(state);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, state.expose_provenance().cast_signed());
            }
        }
        // SAFETY: the pointer stored above, or null before and after the window's life.
        let state = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
        let state = std::ptr::with_exposed_provenance::<State>(state.cast_unsigned());
        if state.is_null() {
            // SAFETY: the arguments of this call.
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        }
        // The host can close the window while it handles an edit: this reference keeps the state
        // alive until the message is done.
        // SAFETY: the window's own reference keeps the pointer valid here.
        let state = unsafe {
            Rc::increment_strong_count(state);
            Rc::from_raw(state)
        };
        // The low word is the signed horizontal position.
        let x = i32::from(lparam as i16);
        match message {
            WM_LBUTTONDOWN => {
                state.dragging.set(true);
                // SAFETY: our window.
                unsafe { SetCapture(hwnd) };
                state.host.begin_edit(GAIN);
                state.drag_to(hwnd, x);
                0
            }
            WM_MOUSEMOVE if state.dragging.get() => {
                state.drag_to(hwnd, x);
                0
            }
            WM_LBUTTONUP => {
                // SAFETY: a plain call; `WM_CAPTURECHANGED` follows and ends the drag.
                unsafe { ReleaseCapture() };
                0
            }
            WM_CAPTURECHANGED => {
                state.end_drag();
                0
            }
            WM_TIMER => {
                state.read_level(hwnd);
                state.redraw_if_changed(hwnd);
                0
            }
            // `draw` covers every pixel.
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                // SAFETY: an all-zero `PAINTSTRUCT` is valid storage for `BeginPaint`; the device
                // context is used only until `EndPaint`.
                unsafe {
                    let mut paint: PAINTSTRUCT = std::mem::zeroed();
                    let dc = BeginPaint(hwnd, &raw mut paint);
                    state.draw(hwnd, dc);
                    EndPaint(hwnd, &raw const paint);
                }
                0
            }
            _ => {
                if message == WM_NCDESTROY {
                    // SAFETY: the window gives back its own reference; `state` still has one.
                    unsafe {
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                        Rc::decrement_strong_count(Rc::as_ptr(&state));
                    }
                }
                // SAFETY: the arguments of this call.
                unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
            }
        }
    }
}
