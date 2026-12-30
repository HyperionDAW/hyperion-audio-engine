//! First-open editor warm-up.
//!
//! Some plug-ins spend many seconds on the first editor of an instance and about one second on
//! later ones. The editor window records slow first opens in
//! [`crate::legacy::slow_editors::SlowEditorList`]; when such a plug-in loads, the application
//! calls [`warm_up`] (under its busy indicator) so the user's first open is a fast second open.
//! The editor is created and attached once in an off-screen, never-activated tool window (64 x 64
//! logical pixels, 200 pixels right of the virtual screen), painted, and closed again.
//!
//! Main (UI) thread only, like [`PluginController::open_editor`], and only while the instance has
//! no open editor (the caller knows that). `HYPERION_EDITOR_WARMUP=0` switches the warm-up off
//! (diagnosis). A sandboxed editor is warmed up the same way: its window is created in the
//! sandbox process inside the off-screen window; the forced paint only covers windows of the
//! calling thread, so a hung sandbox cannot block the UI (the sandbox paints on its own).
//!
//! Windows only for now: macOS (an off-screen `NSWindow`) and Linux (an unmapped X11 window) return
//! [`PluginError::Unsupported`].

use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use crate::{PluginController, PluginError};

/// Environment switch: `0` turns the warm-up off.
pub const ENV_SWITCH: &str = "HYPERION_EDITOR_WARMUP";
/// Size of the off-screen window, in pixels.
pub const WINDOW_SIZE: i32 = 64;
/// Gap between the virtual screen's right edge and the off-screen window, in pixels.
pub const OFFSCREEN_GAP: i32 = 200;

/// What [`warm_up`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarmUp {
    /// The editor was built, attached, painted and closed; the time it took.
    Done(Duration),
    /// The warm-up is switched off ([`ENV_SWITCH`]).
    Disabled,
    /// The plug-in has no editor.
    NoEditor,
}

/// `true` unless [`ENV_SWITCH`] is `0` (surrounding spaces ignored).
pub fn enabled() -> bool {
    enabled_by(std::env::var(ENV_SWITCH).ok().as_deref())
}

/// [`enabled`] for a given value of the switch.
pub fn enabled_by(value: Option<&str>) -> bool {
    value.is_none_or(|v| v.trim() != "0")
}

/// Builds the plug-in's editor once off-screen and closes it again; see the module docs.
///
/// # Errors
/// The window could not be created, the editor failed to open
/// ([`PluginController::open_editor`]), or the plug-in faulted while painting
/// ([`PluginError::Crashed`]; the instance is poisoned). [`PluginError::Unsupported`] off
/// Windows.
pub fn warm_up(controller: &mut dyn PluginController) -> Result<WarmUp, PluginError> {
    if !enabled() {
        return Ok(WarmUp::Disabled);
    }
    if !controller.has_editor() {
        return Ok(WarmUp::NoEditor);
    }
    let started = Instant::now();
    native::warm_up(controller)?;
    Ok(WarmUp::Done(started.elapsed()))
}

/// Opens the editor of a sandboxed instance once off-screen, lets it paint for a moment and
/// closes it: the editor part of a rehearsal ([`crate::rehearsal`]). Unlike [`warm_up`] it runs
/// on a worker thread, whose only window is the off-screen one, and it gives up (`Ok(None)`)
/// once `cancel` is set. Only for an instance in a sandbox process: an in-process editor
/// belongs to the main thread.
///
/// # Errors
/// As [`warm_up`]; [`PluginError::Unsupported`] without the sandbox.
pub(crate) fn rehearse(
    controller: &mut dyn PluginController,
    cancel: &AtomicBool,
) -> Result<Option<Duration>, PluginError> {
    #[cfg(all(windows, feature = "sandbox"))]
    {
        native::rehearse(controller, cancel)
    }
    #[cfg(not(all(windows, feature = "sandbox")))]
    {
        let _ = (controller, cancel);
        Err(PluginError::Unsupported)
    }
}

#[cfg(windows)]
mod native {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, EnumChildWindows, GetSystemMetrics,
        GetWindowThreadProcessId, RegisterClassExW, SM_CXVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN, SW_SHOWNOACTIVATE, ShowWindow, WNDCLASSEXW, WS_CLIPCHILDREN,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
    };

    use super::{OFFSCREEN_GAP, WINDOW_SIZE};
    use crate::{ParentWindow, PluginController, PluginError};

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    /// The off-screen tool window, destroyed on drop.
    struct Offscreen(HWND);

    impl Offscreen {
        fn new() -> Result<Self, PluginError> {
            let class = wide("HyperionEditorWarmUp");
            // SAFETY: the module handle of the running executable.
            let instance = unsafe { GetModuleHandleW(core::ptr::null()) };
            let desc = WNDCLASSEXW {
                cbSize: u32::try_from(size_of::<WNDCLASSEXW>()).unwrap_or(u32::MAX),
                lpfnWndProc: Some(DefWindowProcW),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                // SAFETY: an all-zero `WNDCLASSEXW` is a valid "no extra" value for the rest.
                ..unsafe { core::mem::zeroed() }
            };
            // SAFETY: a valid class description; registering it again fails harmlessly.
            unsafe { RegisterClassExW(&raw const desc) };
            // SAFETY: plain metric queries.
            let (left, width, top) = unsafe {
                (
                    GetSystemMetrics(SM_XVIRTUALSCREEN),
                    GetSystemMetrics(SM_CXVIRTUALSCREEN),
                    GetSystemMetrics(SM_YVIRTUALSCREEN),
                )
            };
            // SAFETY: a top-level window of the registered class on this thread; never
            // activated and outside every monitor.
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    class.as_ptr(),
                    wide("HyperION editor warm-up").as_ptr(),
                    WS_POPUP | WS_CLIPCHILDREN,
                    left.saturating_add(width).saturating_add(OFFSCREEN_GAP),
                    top,
                    WINDOW_SIZE,
                    WINDOW_SIZE,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    instance,
                    core::ptr::null(),
                )
            };
            if hwnd.is_null() {
                return Err(PluginError::Rejected(
                    "the warm-up window could not be created".to_owned(),
                ));
            }
            // SAFETY: our window, shown without activation.
            unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
            Ok(Self(hwnd))
        }
    }

    impl Drop for Offscreen {
        fn drop(&mut self) {
            // SAFETY: our window, on its thread.
            unsafe { DestroyWindow(self.0) };
        }
    }

    /// `true` when every child window of `parent` belongs to this thread (an in-process editor).
    fn children_on_this_thread(parent: HWND) -> bool {
        unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> windows_sys::core::BOOL {
            // SAFETY: `data` is the flag below, alive for the whole enumeration.
            let own = unsafe { &mut *(data as *mut bool) };
            // SAFETY: plain queries on a window handle the system just enumerated.
            let thread = unsafe { GetWindowThreadProcessId(hwnd, core::ptr::null_mut()) };
            // SAFETY: plain query.
            if thread != unsafe { GetCurrentThreadId() } {
                *own = false;
                return 0;
            }
            1
        }
        let mut own = true;
        // SAFETY: `visit` only touches `own`, which outlives the call.
        unsafe { EnumChildWindows(parent, Some(visit), (&raw mut own) as LPARAM) };
        own
    }

    pub(super) fn warm_up(controller: &mut dyn PluginController) -> Result<(), PluginError> {
        let window = Offscreen::new()?;
        let editor = controller.open_editor(ParentWindow::Win32 {
            hwnd: window.0 as isize,
        })?;
        // Attaching and the first paint are where the expensive one-time work happens. Only
        // windows of this thread are painted synchronously (a sandboxed editor's are not).
        let flags = if children_on_this_thread(window.0) {
            RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN | RDW_UPDATENOW
        } else {
            RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN
        };
        let painted = controller.run_shielded(&mut || {
            // SAFETY: our window and its children; the paint runs inside the shield.
            unsafe { RedrawWindow(window.0, core::ptr::null(), core::ptr::null_mut(), flags) };
        });
        drop(editor);
        drop(window);
        painted
    }

    /// See [`super::rehearse`].
    #[cfg(feature = "sandbox")]
    pub(super) fn rehearse(
        controller: &mut dyn PluginController,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Option<std::time::Duration>, PluginError> {
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};

        use crate::EditorOpenPoll;
        use crate::sandbox::dispatch_all;

        /// Between two looks at the open.
        const POLL: Duration = Duration::from_millis(5);
        /// How long the open editor may paint: plug-ins read images and fonts in their first
        /// paint and timer calls.
        const PAINT: Duration = Duration::from_millis(500);

        let began = Instant::now();
        let window = Offscreen::new()?;
        let parent = ParentWindow::Win32 {
            hwnd: window.0 as isize,
        };
        let mut ticket = controller.begin_editor_open(parent, 1.0)?;
        let mut cancelled = false;
        let editor = loop {
            match controller.poll_editor_open(&mut ticket) {
                EditorOpenPoll::Pending => {}
                EditorOpenPoll::Ready(editor) => break editor,
                EditorOpenPoll::Failed(error) => return Err(error),
                EditorOpenPoll::Cancelled => return Ok(None),
            }
            if !cancelled && cancel.load(Ordering::Acquire) {
                // The window stays until the plug-in let go of it.
                controller.cancel_editor_open(&mut ticket);
                cancelled = true;
            }
            dispatch_all();
            std::thread::sleep(POLL);
        };
        let opened = began.elapsed();
        let painting = Instant::now();
        while painting.elapsed() < PAINT && !cancel.load(Ordering::Acquire) {
            controller.idle();
            dispatch_all();
            std::thread::sleep(POLL);
        }
        drop(editor);
        drop(window);
        Ok(Some(opened))
    }
}

#[cfg(not(windows))]
mod native {
    use crate::{PluginController, PluginError};

    pub(super) fn warm_up(_controller: &mut dyn PluginController) -> Result<(), PluginError> {
        Err(PluginError::Unsupported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch() {
        assert!(enabled_by(None));
        assert!(enabled_by(Some("1")));
        assert!(enabled_by(Some("")));
        assert!(!enabled_by(Some(" 0 ")));
        assert!(!enabled_by(Some("0")));
    }
}
