//! The editor of an Audio Unit (macOS): the unit's own Cocoa view when it has one
//! (`kAudioUnitProperty_CocoaUI`: a bundle and a class conforming to `AUCocoaUIBase`), otherwise
//! Apple's generic parameter view (`AUGenericView`, CoreAudioKit), embedded as a subview of the
//! host's `NSView`. Main thread only, as every AppKit call.

use core::ffi::{c_char, c_void};

use super::instance::AuStatus;
use crate::{PluginEditor, PluginError};

type Id = *mut c_void;
type Sel = *const c_void;
type CfRef = *const c_void;

/// `kAudioUnitProperty_CocoaUI`.
const PROPERTY_COCOA_UI: u32 = 31;
/// Size asked of a unit's own view factory (`uiViewForAudioUnit:withSize:`).
const PREFERRED: NsSize = NsSize {
    width: 400.0,
    height: 300.0,
};

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
struct NsSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
struct NsPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
struct NsRect {
    origin: NsPoint,
    size: NsSize,
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    #[cfg(target_arch = "x86_64")]
    fn objc_msgSend_stret();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

// Linked for `NSBundle` / `NSView` and `AUGenericView`.
#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}
#[link(name = "CoreAudioKit", kind = "framework")]
unsafe extern "C" {}

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioUnitGetPropertyInfo(
        unit: *mut c_void,
        id: u32,
        scope: u32,
        element: u32,
        size: *mut u32,
        writable: *mut u8,
    ) -> AuStatus;
    fn AudioUnitGetProperty(
        unit: *mut c_void,
        id: u32,
        scope: u32,
        element: u32,
        data: *mut c_void,
        size: *mut u32,
    ) -> AuStatus;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(object: CfRef);
}

fn sel(name: &[u8]) -> Sel {
    // SAFETY: `name` is a NUL-terminated selector name.
    unsafe { sel_registerName(name.as_ptr().cast()) }
}

fn class(name: &[u8]) -> Id {
    // SAFETY: `name` is a NUL-terminated class name; an unknown class gives null.
    unsafe { objc_getClass(name.as_ptr().cast()) }
}

/// `[receiver name]` returning an object.
///
/// # Safety
/// `receiver` is a valid object (or null) that answers `name` with an object.
unsafe fn send_id(receiver: Id, name: &[u8]) -> Id {
    // SAFETY: `objc_msgSend` called with the signature of the method (caller's contract).
    let f: unsafe extern "C" fn(Id, Sel) -> Id =
        unsafe { core::mem::transmute(objc_msgSend as *const ()) };
    // SAFETY: as above.
    unsafe { f(receiver, sel(name)) }
}

/// `[receiver name:argument]` returning an object.
///
/// # Safety
/// As [`send_id`], for a method taking one object (or pointer) argument.
unsafe fn send_id_id(receiver: Id, name: &[u8], argument: *const c_void) -> Id {
    // SAFETY: the method's signature (caller's contract).
    let f: unsafe extern "C" fn(Id, Sel, *const c_void) -> Id =
        unsafe { core::mem::transmute(objc_msgSend as *const ()) };
    // SAFETY: as above.
    unsafe { f(receiver, sel(name), argument) }
}

/// `[receiver name]` with no result.
///
/// # Safety
/// As [`send_id`], for a method without arguments or result.
unsafe fn send_void(receiver: Id, name: &[u8]) {
    // SAFETY: the method's signature (caller's contract).
    let f: unsafe extern "C" fn(Id, Sel) =
        unsafe { core::mem::transmute(objc_msgSend as *const ()) };
    // SAFETY: as above.
    unsafe { f(receiver, sel(name)) }
}

/// The view's frame (`-[NSView frame]`): a structure returned in memory on x86_64.
///
/// # Safety
/// `view` is a valid `NSView`.
unsafe fn frame(view: Id) -> NsRect {
    #[cfg(target_arch = "x86_64")]
    {
        let mut rect = NsRect {
            origin: NsPoint { x: 0.0, y: 0.0 },
            size: NsSize {
                width: 0.0,
                height: 0.0,
            },
        };
        // SAFETY: `frame` returns an `NSRect`, which x86_64 returns through `objc_msgSend_stret`.
        let f: unsafe extern "C" fn(*mut NsRect, Id, Sel) =
            unsafe { core::mem::transmute(objc_msgSend_stret as *const ()) };
        // SAFETY: as above; `rect` is a valid out-pointer.
        unsafe { f(&raw mut rect, view, sel(b"frame\0")) };
        rect
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        // SAFETY: `frame` returns an `NSRect` in registers on arm64.
        let f: unsafe extern "C" fn(Id, Sel) -> NsRect =
            unsafe { core::mem::transmute(objc_msgSend as *const ()) };
        // SAFETY: as above.
        unsafe { f(view, sel(b"frame\0")) }
    }
}

/// `-[NSView setFrameSize:]`.
///
/// # Safety
/// `view` is a valid `NSView`.
unsafe fn set_frame_size(view: Id, size: NsSize) {
    // SAFETY: the method takes one `NSSize` (two doubles, passed in registers).
    let f: unsafe extern "C" fn(Id, Sel, NsSize) =
        unsafe { core::mem::transmute(objc_msgSend as *const ()) };
    // SAFETY: as above.
    unsafe { f(view, sel(b"setFrameSize:\0"), size) }
}

/// `-[NSView setFrameOrigin:]`.
///
/// # Safety
/// `view` is a valid `NSView`.
unsafe fn set_frame_origin(view: Id, origin: NsPoint) {
    // SAFETY: the method takes one `NSPoint` (two doubles, passed in registers).
    let f: unsafe extern "C" fn(Id, Sel, NsPoint) =
        unsafe { core::mem::transmute(objc_msgSend as *const ()) };
    // SAFETY: as above.
    unsafe { f(view, sel(b"setFrameOrigin:\0"), origin) }
}

/// The unit's own view: `kAudioUnitProperty_CocoaUI` names a bundle and a factory class; the
/// factory makes the view (`uiViewForAudioUnit:withSize:`). Retained; `None` when the unit has
/// no Cocoa view or the bundle or class does not load.
///
/// # Safety
/// `unit` is a valid, open `AudioUnit`; main thread, inside an autorelease pool.
unsafe fn own_view(unit: *mut c_void) -> Option<Id> {
    let mut size = 0_u32;
    let mut writable = 0_u8;
    // SAFETY: valid out-pointers on an open unit.
    let status = unsafe {
        AudioUnitGetPropertyInfo(
            unit,
            PROPERTY_COCOA_UI,
            0,
            0,
            &raw mut size,
            &raw mut writable,
        )
    };
    let pointer = core::mem::size_of::<CfRef>();
    let count = usize::try_from(size).ok()? / pointer;
    if status != 0 || count < 2 {
        return None;
    }
    // `AudioUnitCocoaViewInfo`: the bundle URL, then `count - 1` class names.
    let mut info: Vec<CfRef> = vec![core::ptr::null(); count];
    let mut size = u32::try_from(count * pointer).ok()?;
    // SAFETY: `info` has room for `size` bytes.
    let status = unsafe {
        AudioUnitGetProperty(
            unit,
            PROPERTY_COCOA_UI,
            0,
            0,
            info.as_mut_ptr().cast(),
            &raw mut size,
        )
    };
    if status != 0 {
        return None;
    }
    let (url, class_name) = (info[0], info[1]);
    let view = (!url.is_null() && !class_name.is_null())
        .then(|| {
            // SAFETY: CFURL and CFString are toll-free bridged to NSURL and NSString.
            let bundle = unsafe { send_id_id(class(b"NSBundle\0"), b"bundleWithURL:\0", url) };
            if bundle.is_null() {
                return None;
            }
            // SAFETY: `bundle` is a valid NSBundle; `classNamed:` loads it when needed.
            let factory_class = unsafe { send_id_id(bundle, b"classNamed:\0", class_name) };
            if factory_class.is_null() {
                return None;
            }
            // SAFETY: a class answers `alloc`, the instance `init`.
            let factory = unsafe { send_id(send_id(factory_class, b"alloc\0"), b"init\0") };
            if factory.is_null() {
                return None;
            }
            // SAFETY: the factory conforms to `AUCocoaUIBase`:
            // `- (NSView *)uiViewForAudioUnit:(AudioUnit)unit withSize:(NSSize)size`.
            let make: unsafe extern "C" fn(Id, Sel, *mut c_void, NsSize) -> Id =
                unsafe { core::mem::transmute(objc_msgSend as *const ()) };
            // SAFETY: as above.
            let view = unsafe {
                make(
                    factory,
                    sel(b"uiViewForAudioUnit:withSize:\0"),
                    unit,
                    PREFERRED,
                )
            };
            // SAFETY: `factory` was allocated here; the view does not need it.
            unsafe { send_void(factory, b"release\0") };
            if view.is_null() {
                return None;
            }
            // The view is autoreleased: keep it.
            // SAFETY: `view` is a valid object.
            Some(unsafe { send_id(view, b"retain\0") })
        })
        .flatten();
    for item in info.into_iter().filter(|p| !p.is_null()) {
        // SAFETY: the property hands out retained references; each is released once.
        unsafe { CFRelease(item) };
    }
    view
}

/// Apple's generic parameter view for `unit` (`-[AUGenericView initWithAudioUnit:]`). Retained.
///
/// # Safety
/// `unit` is a valid, open `AudioUnit`; main thread.
unsafe fn generic_view(unit: *mut c_void) -> Option<Id> {
    let generic = class(b"AUGenericView\0");
    if generic.is_null() {
        return None;
    }
    // SAFETY: `alloc` then `initWithAudioUnit:` (one pointer argument) gives a retained view.
    let view = unsafe { send_id_id(send_id(generic, b"alloc\0"), b"initWithAudioUnit:\0", unit) };
    (!view.is_null()).then_some(view)
}

/// Which view an [`AuEditor`] shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewKind {
    /// The unit's own Cocoa view.
    Own,
    /// Apple's generic parameter view.
    Generic,
}

/// An open Audio Unit editor: the view, a subview of the host's `NSView`. Dropping it removes
/// and releases the view.
#[derive(Debug)]
pub struct AuEditor {
    view: Id,
    kind: ViewKind,
    /// Alive while the editor is: how the controller knows the window is open.
    open: Option<std::sync::Arc<()>>,
}

impl AuEditor {
    /// Opens the editor of `unit` in `parent` (an `NSView`).
    ///
    /// # Errors
    /// [`PluginError::Unsupported`] when neither view can be made.
    ///
    /// # Safety
    /// `unit` is a valid, open `AudioUnit` that outlives the editor; `parent` is a valid
    /// `NSView`; main thread.
    pub unsafe fn open(unit: *mut c_void, parent: *mut c_void) -> Result<Self, PluginError> {
        if unit.is_null() || parent.is_null() {
            return Err(PluginError::Unsupported);
        }
        // SAFETY: a pool for the autoreleased objects the calls below make.
        let pool = unsafe { objc_autoreleasePoolPush() };
        // SAFETY: the caller's contract.
        let made = unsafe { own_view(unit) }
            .map(|v| (v, ViewKind::Own))
            // SAFETY: as above.
            .or_else(|| unsafe { generic_view(unit) }.map(|v| (v, ViewKind::Generic)));
        let result = match made {
            Some((view, kind)) => {
                // SAFETY: `parent` is a valid NSView and `view` a retained NSView.
                unsafe {
                    set_frame_origin(view, NsPoint { x: 0.0, y: 0.0 });
                    send_id_id(parent, b"addSubview:\0", view);
                }
                Ok(Self {
                    view,
                    kind,
                    open: None,
                })
            }
            None => Err(PluginError::Unsupported),
        };
        // SAFETY: the pool pushed above.
        unsafe { objc_autoreleasePoolPop(pool) };
        result
    }

    /// Keeps `open` until the editor closes.
    pub(super) fn keep(&mut self, open: std::sync::Arc<()>) {
        self.open = Some(open);
    }

    /// Which view is shown.
    #[must_use]
    pub fn kind(&self) -> ViewKind {
        self.kind
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "view sizes are small positive point counts"
)]
fn points(value: f64) -> u32 {
    value.max(0.0).round() as u32
}

impl PluginEditor for AuEditor {
    fn size(&self) -> (u32, u32) {
        // SAFETY: `view` is a valid NSView while the editor lives.
        let rect = unsafe { frame(self.view) };
        (points(rect.size.width), points(rect.size.height))
    }

    fn can_resize(&self) -> bool {
        self.kind == ViewKind::Generic
    }

    fn set_size(&mut self, width: u32, height: u32) -> (u32, u32) {
        if self.can_resize() {
            // SAFETY: `view` is a valid NSView.
            unsafe {
                set_frame_size(
                    self.view,
                    NsSize {
                        width: f64::from(width),
                        height: f64::from(height),
                    },
                );
            }
        }
        self.size()
    }

    fn set_scale(&mut self, _scale: f64) {
        // AppKit scales views itself (sizes are points).
    }
}

impl Drop for AuEditor {
    fn drop(&mut self) {
        // Closing a view runs the unit's code.
        let _ = crate::shield::call(|| {
            // SAFETY: `view` was retained when the editor opened and is released once.
            unsafe {
                send_void(self.view, b"removeFromSuperview\0");
                send_void(self.view, b"release\0");
            }
        });
    }
}
