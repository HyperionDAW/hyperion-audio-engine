//! The window half: `IPlugView` and `IPlugViewContentScaleSupport` over an [`Editor`]. Runs on the
//! host's UI thread only.
//!
//! The host may call back while it is being called: a resize request answers with `onSize` before
//! it returns. The editor is therefore borrowed for one call at a time, and what arrives in
//! between waits in [`Core`] until that call is done.

use std::cell::{Cell, RefCell};
use std::ffi::{CStr, c_void};
use std::rc::{Rc, Weak};
use std::sync::Arc;

use vst3::Steinberg::Linux::{IRunLoop, IRunLoopTrait, ITimerHandler, ITimerHandlerTrait};
use vst3::Steinberg::Vst::{IComponentHandler, IComponentHandlerTrait, ParamID};
use vst3::Steinberg::{
    FIDString, IPlugFrame, IPlugFrameTrait, IPlugView, IPlugViewContentScaleSupport,
    IPlugViewContentScaleSupportTrait, IPlugViewTrait, TBool, ViewRect, char16, int16, int32,
    kInvalidArgument, kResultFalse, kResultOk, kResultTrue, tresult,
};
use vst3::{Class, ComPtr, ComRef, ComWrapper};

use super::controller::Shared;
use super::{guard, lock};
use crate::editor::{Editor, EditorHost, KeyPress, Monitor, ParentWindow, Size};
use crate::{ParamInfo, Plugin};

/// The parent window type of this platform.
const PLATFORM_TYPE: &CStr = if cfg!(target_os = "windows") {
    c"HWND"
} else if cfg!(target_os = "macos") {
    c"NSView"
} else {
    c"X11EmbedWindowID"
};

/// The interval of [`Editor::idle`] in milliseconds.
const IDLE_MS: u64 = 16;

/// The modifier bits of `onKeyDown`.
const SHIFT: int16 = 1;
const ALTERNATE: int16 = 2;
const COMMAND: int16 = 4;
const CONTROL: int16 = 8;

/// The view of plug-in `P` with one reference for the host; null when it has no editor.
pub(super) fn create<P: Plugin>(shared: &Arc<Shared>) -> *mut IPlugView {
    let Some(editor) = guard(P::editor).flatten() else {
        return std::ptr::null_mut();
    };
    let side = Rc::new(HostSide {
        shared: Arc::clone(shared),
        frame: RefCell::new(None),
        view: Cell::new(std::ptr::null_mut()),
    });
    let core = Rc::new(Core {
        editor: RefCell::new(Some(editor)),
        size: Cell::new(Size::default()),
        told: Cell::new(None),
        waiting_size: Cell::new(None),
        waiting_close: Cell::new(false),
        side: Rc::clone(&side),
    });
    core.with(|_| ());
    let view = ComWrapper::new(View {
        core,
        open: Cell::new(false),
        timer: RefCell::new(None),
    })
    .to_com_ptr::<IPlugView>();
    let Some(view) = view else {
        return std::ptr::null_mut();
    };
    side.view.set(view.as_ptr());
    view.into_raw()
}

/// What [`EditorHost`] reaches: the parameters of the controller and the host's window frame.
pub(crate) struct HostSide {
    shared: Arc<Shared>,
    frame: RefCell<Option<ComPtr<IPlugFrame>>>,
    /// The view itself, as `resizeView` wants it; null once the view is gone.
    view: Cell<*mut IPlugView>,
}

impl HostSide {
    fn param(&self, index: usize) -> Option<&ParamInfo> {
        self.shared.spec.table.get(index)
    }

    fn handler(&self) -> Option<ComPtr<IComponentHandler>> {
        lock(&self.shared.handler).clone()
    }

    pub(crate) fn value(&self, index: usize) -> f64 {
        let normalized = lock(&self.shared.values).get(index).copied();
        match (self.param(index), normalized) {
            (Some(p), Some(v)) => p.to_plain(v),
            _ => 0.0,
        }
    }

    pub(crate) fn text(&self, index: usize) -> String {
        self.param(index)
            .map_or_else(String::new, |p| p.format(self.value(index)))
    }

    pub(crate) fn begin_edit(&self, index: usize) {
        if let (Some(p), Some(handler)) = (self.param(index), self.handler()) {
            // SAFETY: a plain call on the host's handler, which we hold a reference to.
            unsafe { handler.beginEdit(p.param_id()) };
        }
    }

    pub(crate) fn set_value(&self, index: usize, plain: f64) {
        let Some(p) = self.param(index) else {
            return;
        };
        if plain.is_nan() {
            return;
        }
        let id: ParamID = p.param_id();
        let value = p.to_normalized(plain);
        if let Some(slot) = lock(&self.shared.values).get_mut(index) {
            *slot = value;
        }
        if let Some(handler) = self.handler() {
            // SAFETY: a plain call on the host's handler, which we hold a reference to; no lock
            // is held, so the host may call back.
            unsafe { handler.performEdit(id, value) };
        }
    }

    pub(crate) fn end_edit(&self, index: usize) {
        if let (Some(p), Some(handler)) = (self.param(index), self.handler()) {
            // SAFETY: a plain call on the host's handler, which we hold a reference to.
            unsafe { handler.endEdit(p.param_id()) };
        }
    }

    pub(crate) fn monitor(&self) -> Option<Monitor> {
        lock(&self.shared.monitor).as_ref()?.upgrade()
    }

    pub(crate) fn request_resize(&self, size: Size) -> bool {
        let view = self.view.get();
        // Clone out of the cell: the host may call `setFrame` while it answers.
        let frame = self.frame.borrow().clone();
        let (Some(frame), false) = (frame, view.is_null()) else {
            return false;
        };
        let mut rect = rect_of(size);
        // SAFETY: `view` is the live view (cleared when it is dropped), the frame is held by our
        // reference and `rect` outlives the call.
        let result = unsafe { frame.resizeView(view, &raw mut rect) };
        result == kResultTrue
    }
}

fn rect_of(size: Size) -> ViewRect {
    let side = |n: u32| int32::try_from(n).unwrap_or(int32::MAX);
    ViewRect {
        left: 0,
        top: 0,
        right: side(size.width),
        bottom: side(size.height),
    }
}

fn size_of(rect: &ViewRect) -> Size {
    let side = |from: int32, to: int32| u32::try_from(to.saturating_sub(from)).unwrap_or(0);
    Size::new(side(rect.left, rect.right), side(rect.top, rect.bottom))
}

/// The editor and what waits for it.
struct Core {
    /// Borrowed for one call at a time.
    editor: RefCell<Option<Box<dyn Editor>>>,
    /// The editor's size after its last call (the answer while it is borrowed).
    size: Cell<Size>,
    /// The size the host last heard of or set; `None` until then.
    told: Cell<Option<Size>>,
    waiting_size: Cell<Option<Size>>,
    waiting_close: Cell<bool>,
    side: Rc<HostSide>,
}

impl Core {
    /// One call into the editor. `None`: it is busy (the host calls back from inside a call), or
    /// it panicked.
    fn call<T>(&self, f: impl FnOnce(&mut dyn Editor) -> T) -> Option<T> {
        let mut slot = self.editor.try_borrow_mut().ok()?;
        let editor = slot.as_mut()?;
        guard(|| {
            let result = f(editor.as_mut());
            self.size.set(editor.size());
            result
        })
    }

    /// [`Core::call`], then what arrived while the editor was busy.
    fn with<T>(&self, f: impl FnOnce(&mut dyn Editor) -> T) -> Option<T> {
        let result = self.call(f);
        self.settle();
        result
    }

    fn settle(&self) {
        if self.editor.try_borrow_mut().is_err() {
            return;
        }
        // An editor that answers every size with another request must not keep us here.
        for _ in 0..8 {
            let Some(size) = self.waiting_size.take() else {
                break;
            };
            self.call(|e| e.set_size(size));
        }
        if self.waiting_close.take() {
            self.call(|e| e.close());
        }
    }

    fn set_size(&self, size: Size) {
        self.told.set(Some(size));
        self.waiting_size.set(Some(size));
        self.settle();
    }

    fn close(&self) {
        self.waiting_close.set(true);
        self.settle();
    }

    /// Asks the host for the editor's size when it is not the one the host knows.
    fn tell_size(&self) {
        let size = self.size.get();
        if self.told.get() != Some(size) {
            let _ = self.side.request_resize(size);
        }
    }
}

struct View {
    core: Rc<Core>,
    open: Cell<bool>,
    timer: RefCell<Option<Timer>>,
}

impl Class for View {
    type Interfaces = (IPlugView, IPlugViewContentScaleSupport);
}

impl View {
    fn close(&self) {
        // Taken out first: the host may call back while the timer stops.
        let timer = self.timer.take();
        drop(timer);
        if self.open.replace(false) {
            self.core.close();
        }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        self.close();
        // An `EditorHost` may outlive the view: it then reaches no window any more.
        self.core.side.view.set(std::ptr::null_mut());
        let frame = self.core.side.frame.take();
        drop(frame);
        let editor = self
            .core
            .editor
            .try_borrow_mut()
            .ok()
            .and_then(|mut e| e.take());
        guard(move || drop(editor));
    }
}

fn is_our_platform(kind: FIDString) -> bool {
    // SAFETY: the host passes a NUL-terminated string, or null (checked first).
    !kind.is_null() && unsafe { CStr::from_ptr(kind) } == PLATFORM_TYPE
}

fn parent_window(parent: *mut c_void) -> ParentWindow {
    if cfg!(target_os = "windows") {
        ParentWindow::Win32 { hwnd: parent }
    } else if cfg!(target_os = "macos") {
        ParentWindow::AppKit { ns_view: parent }
    } else {
        // X11 passes the window id in the pointer; ids are 32 bits.
        ParentWindow::X11 {
            window: parent.addr() as u32,
        }
    }
}

impl IPlugViewTrait for View {
    unsafe fn isPlatformTypeSupported(&self, kind: FIDString) -> tresult {
        if is_our_platform(kind) {
            kResultTrue
        } else {
            kResultFalse
        }
    }

    unsafe fn attached(&self, parent: *mut c_void, kind: FIDString) -> tresult {
        if parent.is_null() || !is_our_platform(kind) {
            return kInvalidArgument;
        }
        if self.open.get() {
            return kResultFalse;
        }
        // Some hosts read the size only after this call. They are asked to resize when `open`
        // changes the size, not because they have not asked yet.
        self.core.with(|_| ());
        if self.core.told.get().is_none() {
            self.core.told.set(Some(self.core.size.get()));
        }
        let host = EditorHost(Rc::clone(&self.core.side));
        let opened = self.core.with(|e| e.open(parent_window(parent), host));
        if !matches!(opened, Some(Ok(()))) {
            return kResultFalse;
        }
        self.open.set(true);
        if cfg!(target_os = "linux") {
            let timer = Timer::start(&self.core);
            *self.timer.borrow_mut() = timer;
        }
        self.core.tell_size();
        kResultOk
    }

    unsafe fn removed(&self) -> tresult {
        self.close();
        kResultOk
    }

    unsafe fn onWheel(&self, _distance: f32) -> tresult {
        kResultFalse
    }

    unsafe fn onKeyDown(&self, key: char16, code: int16, modifiers: int16) -> tresult {
        let press = KeyPress {
            character: char::from_u32(u32::from(key)).filter(|c| *c != '\0'),
            code,
            shift: modifiers & SHIFT != 0,
            alt: modifiers & ALTERNATE != 0,
            command: modifiers & COMMAND != 0,
            control: modifiers & CONTROL != 0,
        };
        if self.open.get() && self.core.with(|e| e.key(press)) == Some(true) {
            kResultTrue
        } else {
            kResultFalse
        }
    }

    unsafe fn onKeyUp(&self, _key: char16, _code: int16, _modifiers: int16) -> tresult {
        kResultFalse
    }

    unsafe fn getSize(&self, size: *mut ViewRect) -> tresult {
        if size.is_null() {
            return kInvalidArgument;
        }
        self.core.with(|_| ());
        let now = self.core.size.get();
        self.core.told.set(Some(now));
        // SAFETY: a non-null out-pointer from the host.
        unsafe { *size = rect_of(now) };
        kResultOk
    }

    unsafe fn onSize(&self, new_size: *mut ViewRect) -> tresult {
        // SAFETY: the host passes the new size for the call, or null.
        let Some(rect) = (unsafe { new_size.as_ref() }) else {
            return kInvalidArgument;
        };
        self.core.set_size(size_of(rect));
        kResultOk
    }

    unsafe fn onFocus(&self, _state: TBool) -> tresult {
        kResultOk
    }

    unsafe fn setFrame(&self, frame: *mut IPlugFrame) -> tresult {
        // SAFETY: the host passes its frame (valid for the call) or null; `to_com_ptr` adds the
        // reference we keep.
        let frame = unsafe { ComRef::from_raw(frame) }.map(|f| f.to_com_ptr());
        let old = self.core.side.frame.replace(frame);
        drop(old);
        kResultOk
    }

    unsafe fn canResize(&self) -> tresult {
        if self.core.with(|e| e.resizable()) == Some(true) {
            kResultTrue
        } else {
            kResultFalse
        }
    }

    unsafe fn checkSizeConstraint(&self, rect: *mut ViewRect) -> tresult {
        // SAFETY: the host passes a size to correct, valid and writable for the call, or null.
        let Some(rect) = (unsafe { rect.as_mut() }) else {
            return kInvalidArgument;
        };
        let wanted = size_of(rect);
        let Some(size) = self.core.with(|e| e.constrain(wanted)) else {
            return kResultFalse;
        };
        let fixed = rect_of(size);
        rect.right = rect.left.saturating_add(fixed.right);
        rect.bottom = rect.top.saturating_add(fixed.bottom);
        kResultTrue
    }
}

impl IPlugViewContentScaleSupportTrait for View {
    unsafe fn setContentScaleFactor(&self, factor: f32) -> tresult {
        if !factor.is_finite() || factor <= 0.0 {
            return kInvalidArgument;
        }
        if self.core.with(|e| e.set_scale(f64::from(factor))).is_none() {
            return kResultFalse;
        }
        // Before `attached` the host still asks for the size itself.
        if self.open.get() {
            self.core.tell_size();
        }
        kResultOk
    }
}

/// The host timer behind [`Editor::idle`]; stops when dropped.
struct Timer {
    run_loop: ComPtr<IRunLoop>,
    handler: ComPtr<ITimerHandler>,
}

impl Timer {
    /// `None` when the host's frame has no run loop (the editor then gets no `idle` calls).
    fn start(core: &Rc<Core>) -> Option<Self> {
        let run_loop = core.side.frame.borrow().as_ref()?.cast::<IRunLoop>()?;
        let handler = ComWrapper::new(Tick(Rc::downgrade(core))).to_com_ptr::<ITimerHandler>()?;
        // SAFETY: both objects are alive; the host adds its own reference to the handler.
        let result = unsafe { run_loop.registerTimer(handler.as_ptr(), IDLE_MS) };
        (result == kResultOk).then_some(Self { run_loop, handler })
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        // SAFETY: the pair registered in `start`, still alive.
        unsafe { self.run_loop.unregisterTimer(self.handler.as_ptr()) };
    }
}

struct Tick(Weak<Core>);

impl Class for Tick {
    type Interfaces = (ITimerHandler,);
}

impl ITimerHandlerTrait for Tick {
    unsafe fn onTimer(&self) {
        if let Some(core) = self.0.upgrade() {
            core.with(|e| e.idle());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rectangles_become_sizes() {
        let rect = |left, top, right, bottom| ViewRect {
            left,
            top,
            right,
            bottom,
        };
        assert_eq!(size_of(&rect(10, 20, 110, 70)), Size::new(100, 50));
        assert_eq!(size_of(&rect(5, 5, 0, 0)), Size::new(0, 0), "upside down");
        assert_eq!(size_of(&rect(int32::MIN, 0, int32::MAX, 1)).height, 1);
        let back = rect_of(Size::new(u32::MAX, 7));
        assert_eq!((back.right, back.bottom), (int32::MAX, 7));
    }
}
