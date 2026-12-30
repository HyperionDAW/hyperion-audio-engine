//! Editor embedding: the plugin's `IPlugView` attached to a native parent window, the host's
//! `IPlugFrame` answering resize requests, and content scaling for HiDPI displays.
//!
//! Sizes cross the VST3 boundary in physical pixels on Windows and Linux and in points on macOS
//! (the legacy host behaved the same); [`PluginEditor`] works in logical pixels, so values are
//! divided or multiplied by the content scale factor on the way.
//!
//! Resize negotiation: a `resizeView` from the plugin is granted with `onSize` right away and
//! reported as [`HostEvent::ResizeRequested`]. While the host itself is resizing or rescaling the
//! view ([`PluginEditor::set_size`], [`PluginEditor::set_scale`]) a `resizeView` is only noted:
//! it is granted once the host call returned. It raises an event only when the granted logical
//! size differs from the one the host set (`set_size`) or had before (`set_scale`); otherwise
//! the caller reads the outcome from the editor (no feedback loop between host and plugin).

use core::mem::ManuallyDrop;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::thread::ThreadId;

use crate::editor_open::{OpenClock, OpenStep};

use vst3::Steinberg::Vst::{IEditControllerTrait, ViewType};
use vst3::Steinberg::{
    FIDString, IPlugFrame, IPlugFrameTrait, IPlugView, IPlugViewContentScaleSupport,
    IPlugViewContentScaleSupportTrait, IPlugViewTrait, KeyModifier_, ViewRect, kInternalError,
    kInvalidArgument, kPlatformTypeHWND, kPlatformTypeNSView, kPlatformTypeX11EmbedWindowID,
    kResultFalse, kResultTrue, tresult,
};
use vst3::{Class, ComPtr, ComRef, ComWrapper};

use super::host::{EditShared, callback, lock, plugin_memory};
use super::instance::Vst3Core;
use super::util::ok;
use crate::{
    HostEvent, KeyAnswer, KeyModifiers, OfferedKey, ParentWindow, PluginEditor, PluginError,
};

/// `true` where VST3 view sizes are physical pixels (all platforms except macOS).
const PHYSICAL_PIXELS: bool = !cfg!(target_os = "macos");

fn sane_scale(scale: f64) -> f64 {
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

/// VST3 size (physical pixels or points) to logical pixels.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is clamped to 0..=i32::MAX and rounded before the cast"
)]
fn to_logical(extent: i32, scale: f64) -> u32 {
    let extent = extent.max(0);
    if PHYSICAL_PIXELS {
        (f64::from(extent) / scale).round() as u32
    } else {
        extent.cast_unsigned()
    }
}

/// Logical pixels to the VST3 size unit.
#[allow(
    clippy::cast_possible_truncation,
    reason = "the value is clamped to the i32 range before the cast"
)]
fn to_view(extent: u32, scale: f64) -> i32 {
    let value = if PHYSICAL_PIXELS {
        (f64::from(extent) * scale).round()
    } else {
        f64::from(extent)
    };
    value.clamp(0.0, f64::from(i32::MAX)) as i32
}

fn logical_size(rect: &ViewRect, scale: f64) -> (u32, u32) {
    (
        to_logical(rect.right - rect.left, scale),
        to_logical(rect.bottom - rect.top, scale),
    )
}

/// The host side of an open editor (`IPlugFrame`).
pub(crate) struct PlugFrame {
    /// The attached view (not owned; cleared before the view is released).
    view: AtomicPtr<IPlugView>,
    /// Content scale factor as `f64` bits.
    scale_bits: AtomicU64,
    /// The host is inside its own size or scale call.
    host_sizing: AtomicBool,
    /// Size the plugin asked for during that call (granted afterwards).
    pending: Mutex<Option<ViewRect>>,
    shared: Arc<EditShared>,
    /// The instance, to shield the `onSize` answer and stop calling a poisoned plug-in (weak:
    /// a plug-in may keep the frame after the editor is gone).
    core: Weak<Vst3Core>,
}

impl Class for PlugFrame {
    type Interfaces = (IPlugFrame,);
}

impl IPlugFrameTrait for PlugFrame {
    unsafe fn resizeView(&self, view: *mut IPlugView, new_size: *mut ViewRect) -> tresult {
        // The plug-in may call this from its own window procedure or thread, with no shielded
        // plug-in call around it: the rectangle is read and `onSize` made inside the shield.
        callback(kInternalError, || {
            if new_size.is_null() {
                return kInvalidArgument;
            }
            let Some(core) = self.core.upgrade() else {
                return kResultFalse;
            };
            if core.is_poisoned() {
                return kResultFalse;
            }
            let target = if view.is_null() {
                self.view.load(Ordering::Acquire)
            } else {
                view
            };
            // SAFETY: `target` is the plugin's own live view pointer (or the one this frame was
            // attached to, which outlives the frame's registration).
            let Some(target) = (unsafe { ComRef::from_raw(target) }) else {
                return kInvalidArgument;
            };
            // SAFETY: the plugin passes a rectangle for the duration of the call; a bad pointer
            // faults inside the shield.
            let Some(mut rect) = plugin_memory(|| unsafe { *new_size }) else {
                return kInvalidArgument;
            };
            if self.host_sizing.load(Ordering::Acquire) {
                *lock(&self.pending) = Some(rect);
                return kResultTrue;
            }
            // The request is always granted: the host answers with `onSize` right away (legacy
            // behaviour) and tells the application to resize the native window.
            // A fault in `onSize` poisons the instance.
            let resized = core.guarded(|| {
                // SAFETY: plain call into the plugin's view with a valid rectangle.
                unsafe { target.onSize(&raw mut rect) }
            });
            if resized.is_none() {
                return kResultFalse;
            }
            self.announce(&rect);
            kResultTrue
        })
    }
}

impl PlugFrame {
    /// Tells the application the view is now `rect` (VST3 units), so the native window
    /// follows.
    fn announce(&self, rect: &ViewRect) {
        let scale = f64::from_bits(self.scale_bits.load(Ordering::Acquire));
        let (width, height) = logical_size(rect, scale);
        self.shared
            .push_event(HostEvent::ResizeRequested { width, height });
    }
}

/// Width and height of a VST3 rectangle.
fn extent(rect: &ViewRect) -> (i32, i32) {
    (rect.right - rect.left, rect.bottom - rect.top)
}

/// Native handle and VST3 platform type for a parent window.
fn native_parent(parent: ParentWindow) -> Result<(*mut c_void, FIDString), PluginError> {
    match parent {
        ParentWindow::Win32 { hwnd } => Ok((
            std::ptr::with_exposed_provenance_mut(hwnd.cast_unsigned()),
            kPlatformTypeHWND,
        )),
        ParentWindow::AppKit { ns_view } => Ok((ns_view, kPlatformTypeNSView)),
        ParentWindow::X11 { window } => {
            let window = usize::try_from(window)
                .map_err(|_| PluginError::Rejected("X11 window id out of range".into()))?;
            Ok((
                std::ptr::with_exposed_provenance_mut(window),
                kPlatformTypeX11EmbedWindowID,
            ))
        }
    }
}

/// An open VST3 editor. Main thread only; dropping it detaches and releases the view. Every
/// view call runs inside the crash shield; once the instance is poisoned the view is no longer
/// called and is leaked on drop.
pub struct Vst3Editor {
    view: ManuallyDrop<ComPtr<IPlugView>>,
    scale_support: ManuallyDrop<Option<ComPtr<IPlugViewContentScaleSupport>>>,
    frame: ComWrapper<PlugFrame>,
    scale: f64,
    owner: ThreadId,
    /// Keeps the controller and module alive until the view is gone (declared last: dropped
    /// after the view).
    core: Arc<Vst3Core>,
}

impl core::fmt::Debug for Vst3Editor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Vst3Editor")
            .field("scale", &self.scale)
            .finish_non_exhaustive()
    }
}

impl Vst3Editor {
    /// Creates the controller's editor view and attaches it to `parent`.
    pub(crate) fn open(
        core: Arc<Vst3Core>,
        shared: Arc<EditShared>,
        parent: ParentWindow,
        clock: &mut OpenClock,
    ) -> Result<Self, PluginError> {
        // The fault (code and, for a C++ exception, its type and text) goes into the error, so
        // a log or a sweep row tells which call failed and how.
        let crashed = || {
            PluginError::Crashed(core.fault().map_or_else(
                || "the plugin crashed and is disabled".to_owned(),
                |f| match crate::shield::cpp_exception_detail() {
                    Some(detail) if f.code == 0xE06D_7363 => {
                        format!("the editor faulted: {f}: {detail}")
                    }
                    _ => format!("the editor faulted: {f}"),
                },
            ))
        };
        let controller = core.controller.as_ref().ok_or(PluginError::Unsupported)?;
        // SAFETY: plain call on the plugin main thread; the result is an owned reference or null.
        let raw = core
            .guarded(|| unsafe { controller.createView(ViewType::kEditor) })
            .ok_or_else(crashed)?;
        // SAFETY: `createView` hands over one reference.
        let view = unsafe { ComPtr::from_raw(raw) }.ok_or(PluginError::Unsupported)?;
        let (handle, platform) = native_parent(parent)?;
        // SAFETY: `platform` is a static NUL-terminated string.
        let supported = core.guarded(|| unsafe { view.isPlatformTypeSupported(platform) });
        if core.is_poisoned() {
            core::mem::forget(view);
            return Err(crashed());
        }
        if !supported.is_some_and(ok) {
            return Err(PluginError::Rejected(
                "the editor does not support this window system".into(),
            ));
        }
        let frame = ComWrapper::new(PlugFrame {
            view: AtomicPtr::new(view.as_ptr()),
            scale_bits: AtomicU64::new(1.0f64.to_bits()),
            host_sizing: AtomicBool::new(false),
            pending: Mutex::new(None),
            shared,
            core: Arc::downgrade(&core),
        });
        let frame_ref = frame
            .as_com_ref::<IPlugFrame>()
            .ok_or(PluginError::Unsupported)?;
        clock.enter(OpenStep::Attach);
        // SAFETY: the frame lives as long as the editor and is unregistered in `Drop`.
        core.guarded(|| unsafe { view.setFrame(frame_ref.as_ptr()) });
        // SAFETY: `handle` is the caller's native window of the type named by `platform`.
        let attached = core.guarded(|| unsafe { view.attached(handle, platform) });
        if core.is_poisoned() {
            core::mem::forget(view);
            core::mem::forget(frame);
            return Err(crashed());
        }
        if !attached.is_some_and(ok) {
            // SAFETY: unregister the frame before the view is released.
            core.guarded(|| unsafe { view.setFrame(core::ptr::null_mut()) });
            if core.is_poisoned() {
                core::mem::forget(view);
                core::mem::forget(frame);
                return Err(crashed());
            }
            return Err(PluginError::Rejected(
                "the editor refused the parent window".into(),
            ));
        }
        let scale_support = view.cast::<IPlugViewContentScaleSupport>();
        Ok(Self {
            view: ManuallyDrop::new(view),
            scale_support: ManuallyDrop::new(scale_support),
            frame,
            scale: 1.0,
            owner: std::thread::current().id(),
            core,
        })
    }

    fn check_thread(&self) {
        debug_assert_eq!(
            std::thread::current().id(),
            self.owner,
            "VST3 editor used off the plugin main thread"
        );
    }

    /// The view's rectangle in VST3 units (`None` when the plugin does not answer).
    fn view_rect(&self) -> Option<ViewRect> {
        let mut rect = ViewRect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: valid out-pointer.
        let result = self
            .core
            .guarded(|| unsafe { self.view.getSize(&raw mut rect) });
        result.is_some_and(ok).then_some(rect)
    }

    /// Runs a host-initiated size or scale call: a resize request the plugin makes meanwhile
    /// is granted afterwards with `onSize`. Returns the granted rectangle, which the caller
    /// announces when it is not the size the host itself set (a plugin that grows while it
    /// applies a scale factor would otherwise leave the window at the old size).
    fn host_sizing(&self, call: impl FnOnce()) -> Option<ViewRect> {
        self.frame.host_sizing.store(true, Ordering::Release);
        *lock(&self.frame.pending) = None;
        call();
        self.frame.host_sizing.store(false, Ordering::Release);
        let mut rect = lock(&self.frame.pending).take()?;
        // SAFETY: valid in/out rectangle; the plugin asked for exactly this size.
        self.core
            .guarded(|| unsafe { self.view.onSize(&raw mut rect) });
        Some(rect)
    }

    /// Content scale factor last set with [`PluginEditor::set_scale`].
    pub fn scale(&self) -> f64 {
        self.scale
    }

    /// `true` when the view implements `IPlugViewContentScaleSupport`.
    pub fn supports_content_scale(&self) -> bool {
        self.scale_support.is_some()
    }
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "VST3 content scale factors are f32 by definition"
)]
fn scale_factor(scale: f64) -> f32 {
    scale as f32
}

/// `KeyModifier` bits of the held modifiers.
fn modifier_bits(modifiers: KeyModifiers) -> i16 {
    let mut bits = 0;
    for (held, bit) in [
        (modifiers.shift, KeyModifier_::kShiftKey),
        (modifiers.alt, KeyModifier_::kAlternateKey),
        (modifiers.command, KeyModifier_::kCommandKey),
        (modifiers.control, KeyModifier_::kControlKey),
    ] {
        if held {
            // The four bits are 1, 2, 4 and 8.
            bits |= i16::try_from(bit).unwrap_or(0);
        }
    }
    bits
}

impl PluginEditor for Vst3Editor {
    fn size(&self) -> (u32, u32) {
        self.check_thread();
        self.view_rect()
            .map_or((0, 0), |rect| logical_size(&rect, self.scale))
    }

    fn native_size(&self) -> (u32, u32) {
        self.check_thread();
        self.view_rect().map_or((0, 0), |rect| {
            (
                (rect.right - rect.left).max(0).cast_unsigned(),
                (rect.bottom - rect.top).max(0).cast_unsigned(),
            )
        })
    }

    fn set_focus(&mut self, focused: bool) {
        self.check_thread();
        // SAFETY: plain notification on the plugin main thread.
        self.core
            .guarded(|| unsafe { self.view.onFocus(u8::from(focused)) });
    }

    fn wheel(&mut self, distance: f32) -> bool {
        self.check_thread();
        // SAFETY: plain notification on the plugin main thread.
        self.core.guarded(|| unsafe { self.view.onWheel(distance) }) == Some(kResultTrue)
    }

    fn offer_key(&mut self, key: OfferedKey) -> KeyAnswer {
        self.check_thread();
        // A character outside the basic plane has no `char16`; the key code still goes.
        let unit = key
            .character
            .and_then(|c| u16::try_from(u32::from(c)).ok())
            .unwrap_or(0);
        let code = key.key.map_or(0, |k| i16::from(k.code()));
        let modifiers = modifier_bits(key.modifiers);
        // SAFETY: plain notification on the plugin main thread.
        let result = self
            .core
            .guarded(|| unsafe { self.view.onKeyDown(unit, code, modifiers) });
        match result {
            Some(result) if result == kResultTrue => KeyAnswer::Consumed,
            Some(_) => KeyAnswer::NotConsumed,
            None => KeyAnswer::Unsupported,
        }
    }

    fn can_resize(&self) -> bool {
        self.check_thread();
        // SAFETY: plain query.
        self.core
            .guarded(|| unsafe { self.view.canResize() })
            .is_some_and(ok)
    }

    fn set_size(&mut self, width: u32, height: u32) -> (u32, u32) {
        if !self.can_resize() {
            return self.size();
        }
        let mut rect = ViewRect {
            left: 0,
            top: 0,
            right: to_view(width, self.scale),
            bottom: to_view(height, self.scale),
        };
        let granted = self.host_sizing(|| {
            // SAFETY: valid in/out rectangle; the plugin adjusts it to its constraints first.
            self.core.guarded(|| unsafe {
                self.view.checkSizeConstraint(&raw mut rect);
                self.view.onSize(&raw mut rect);
            });
        });
        // The caller reads the size this returns; only a different size the plugin asked
        // for meanwhile is announced (an echo of the host's own size would loop back).
        if let Some(granted) = granted.filter(|g| extent(g) != extent(&rect)) {
            self.frame.announce(&granted);
        }
        self.size()
    }

    fn set_scale(&mut self, scale: f64) {
        self.check_thread();
        let scale = sane_scale(scale);
        let before = self.size();
        self.scale = scale;
        self.frame
            .scale_bits
            .store(scale.to_bits(), Ordering::Release);
        if let Some(support) = self.scale_support.as_ref() {
            let granted = self.host_sizing(|| {
                // SAFETY: plain call; the plugin may answer with `IPlugFrame::resizeView`.
                self.core
                    .guarded(|| unsafe { support.setContentScaleFactor(scale_factor(scale)) });
            });
            // A plugin that only rescales its physical size keeps its logical size: the
            // application already resizes the window for the new scale, so only a different
            // logical size is announced (an echo would make the window follow twice).
            if let Some(granted) = granted.filter(|g| logical_size(g, scale) != before) {
                self.frame.announce(&granted);
            }
        }
    }
}

impl Drop for Vst3Editor {
    fn drop(&mut self) {
        // SAFETY: detach before release, as the VST3 view life cycle requires.
        self.core.guarded(|| unsafe {
            self.view.removed();
            self.view.setFrame(core::ptr::null_mut());
        });
        self.frame
            .view
            .store(core::ptr::null_mut(), Ordering::Release);
        if self.core.is_poisoned() {
            // The plugin may still hold the frame; leak the view and keep the frame alive.
            core::mem::forget(self.frame.clone());
            return;
        }
        // SAFETY: dropped exactly once, here.
        unsafe {
            ManuallyDrop::drop(&mut self.scale_support);
            ManuallyDrop::drop(&mut self.view);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_conversion() {
        assert_eq!(to_view(400, 1.0), 400);
        assert_eq!(sane_scale(f64::NAN).to_bits(), 1.0f64.to_bits());
        assert_eq!(sane_scale(-2.0).to_bits(), 1.0f64.to_bits());
        let rect = ViewRect {
            left: 10,
            top: 20,
            right: 810,
            bottom: 620,
        };
        if PHYSICAL_PIXELS {
            assert_eq!(to_view(400, 1.5), 600);
            assert_eq!(logical_size(&rect, 2.0), (400, 300));
        } else {
            assert_eq!(to_view(400, 1.5), 400);
            assert_eq!(logical_size(&rect, 2.0), (800, 600));
        }
        assert_eq!(to_logical(-5, 1.0), 0);
    }

    #[test]
    fn parent_handles() {
        // Platform type constants are fresh pointers on every use: compare the strings.
        // SAFETY: the platform types are static NUL-terminated strings.
        let name = |p: FIDString| unsafe { std::ffi::CStr::from_ptr(p) }.to_owned();
        let (handle, platform) = native_parent(ParentWindow::Win32 { hwnd: 0x1234 }).unwrap();
        assert_eq!(handle.addr(), 0x1234);
        assert_eq!(name(platform), c"HWND".to_owned());
        let (handle, platform) = native_parent(ParentWindow::X11 { window: 7 }).unwrap();
        assert_eq!(handle.addr(), 7);
        assert_eq!(name(platform), c"X11EmbedWindowID".to_owned());
    }
}
