//! The VST3 surface of an SDK plug-in: a split component (processor) and controller joined by
//! `IConnectionPoint`, a factory over the classes of [`crate::export_vst3!`] and the module
//! entries. Not part of the stable API; use [`crate::export_vst3!`].
//!
//! FFI: every `unsafe` block here touches host-provided COM pointers or out-pointers. The VST3
//! calling contract guarantees they are valid (or null, which is checked) for the duration of the
//! call; the SAFETY notes name the pointer and the contract.
#![allow(
    clippy::cast_possible_truncation,
    reason = "VST3 counts, indices and ids are int32/uint32; the SDK's counts are small and \
              checked where they come from the host"
)]
#![allow(
    clippy::unnecessary_cast,
    reason = "VST3 enum constants are c_int on Windows and c_uint elsewhere"
)]

mod component;
mod controller;
mod factory;
mod view;

use std::ffi::{CStr, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use vst3::Steinberg::Vst::{
    IAttributeListTrait, IConnectionPoint, IConnectionPointTrait, IHostApplication,
    IHostApplicationTrait, IMessage, IMessageTrait,
};
use vst3::Steinberg::{
    IBStream, IBStreamTrait, TUID, kInvalidArgument, kResultFalse, kResultOk, tresult,
};
use vst3::{ComPtr, ComRef, Interface};

use crate::{BusConfig, ParamFlags, ParamInfo, ParamTable, Plugin, PluginInfo};

pub use factory::get_plugin_factory;
pub(crate) use view::HostSide;

/// The SDK version classes report.
pub(crate) const SDK_VERSION: &str = "VST 3.8.0";
/// The key of the bypass parameter the wrapper adds when a plug-in declares none.
pub const BYPASS_KEY: &str = "hyperion.bypass";
/// Message from the component to the controller: the latency changed (attribute `frames`).
const MSG_LATENCY: &CStr = c"hyperion.latency";
/// Message from the component to the controller: where the window finds the instance's live
/// signals (attribute `number`, see [`crate::Monitor`]).
const MSG_MONITOR: &CStr = c"hyperion.monitor";
/// Automation points kept per parameter and block (more are dropped; the last value wins).
pub(crate) const MAX_POINTS: usize = 256;
/// Events kept per block (notes plus MIDI controller points, with those of empty blocks before
/// it); later ones are dropped, a note off last.
pub(crate) const MAX_EVENTS: usize = 2048;

/// One class of a module: how to describe and create it. Built by [`crate::export_vst3!`].
#[derive(Debug, Clone, Copy)]
pub struct ClassEntry {
    pub(crate) info: fn() -> PluginInfo,
    pub(crate) create_component: fn() -> Option<ComPtr<vst3::Steinberg::FUnknown>>,
    pub(crate) create_controller: fn() -> Option<ComPtr<vst3::Steinberg::FUnknown>>,
}

/// Runs plug-in code: a panic in it becomes `None` instead of unwinding into the host. (The
/// caller decides what a half-done call means for the plug-in.)
pub(crate) fn guard<T>(f: impl FnOnce() -> T) -> Option<T> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(value) => Some(value),
        Err(payload) => {
            // The payload is plug-in data too: dropping it could panic again.
            std::mem::forget(payload);
            None
        }
    }
}

/// The description of `P`; without one (a panic) the class is not listed.
fn info_of<P: Plugin>() -> PluginInfo {
    guard(P::info).unwrap_or(PluginInfo::RUNTIME)
}

impl ClassEntry {
    /// The entry of plug-in `P`.
    #[must_use]
    pub const fn of<P: Plugin>() -> Self {
        Self {
            info: info_of::<P>,
            create_component: component::create::<P>,
            create_controller: controller::create::<P>,
        }
    }
}

/// What both halves know about a plug-in: its description, the full parameter table (with the
/// bypass parameter) and the buses.
#[derive(Debug)]
pub(crate) struct Spec {
    pub(crate) info: PluginInfo,
    pub(crate) table: ParamTable,
    pub(crate) bypass: usize,
    pub(crate) buses: BusConfig,
}

impl Spec {
    /// `None` when the plug-in's parameter list is invalid (a development error that
    /// [`crate::check_plugin`] names: the class then cannot be created, and the host reports it).
    pub(crate) fn of<P: Plugin>() -> Option<Arc<Self>> {
        let (info, mut params, buses) = guard(|| (P::info(), P::params(), P::buses()))?;
        if !params.iter().any(|p| p.flags.contains(ParamFlags::BYPASS)) {
            params.push(ParamInfo::toggle(BYPASS_KEY, "Bypass", false).flags(ParamFlags::BYPASS));
        }
        let table = ParamTable::new(params).ok()?;
        let bypass = table.bypass_index()?;
        Some(Arc::new(Self {
            info,
            table,
            bypass,
            buses,
        }))
    }

    /// MIDI channels mapped as hidden controller parameters (0 without an event input).
    pub(crate) fn midi_channels(&self) -> u8 {
        if self.buses.event_input {
            self.buses.midi_channels.min(16)
        } else {
            0
        }
    }

    /// The hidden MIDI parameters, after the table's own.
    pub(crate) fn midi_param_count(&self) -> usize {
        usize::from(self.midi_channels()) * crate::events::MIDI_SLOTS as usize
    }

    /// The default normalized values.
    pub(crate) fn defaults(&self) -> Vec<f64> {
        self.table
            .as_slice()
            .iter()
            .map(|p| p.to_normalized(p.default))
            .collect()
    }
}

pub(crate) fn tuid(id: &crate::ClassId) -> TUID {
    id.map(|b| b as c_char)
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Puts `new` in `slot` and drops the old value after the lock is free: the last release of a host
/// object may call back into the plug-in.
pub(crate) fn swap<T>(slot: &Mutex<T>, new: T) {
    let old = std::mem::replace(&mut *lock(slot), new);
    drop(old);
}

/// Copies `src` into a NUL-terminated `char8` array (cut at a character boundary).
pub(crate) fn copy_cstring(src: &str, dst: &mut [c_char]) {
    let mut n = src.len().min(dst.len().saturating_sub(1));
    while !src.is_char_boundary(n) {
        n -= 1;
    }
    for (d, s) in dst.iter_mut().zip(src.bytes().take(n)) {
        *d = s as c_char;
    }
    if let Some(end) = dst.get_mut(n) {
        *end = 0;
    }
}

/// Copies `src` into a NUL-terminated UTF-16 array.
pub(crate) fn copy_wstring(src: &str, dst: &mut [u16]) {
    let room = dst.len().saturating_sub(1);
    let mut n = 0;
    for (d, s) in dst.iter_mut().take(room).zip(src.encode_utf16()) {
        *d = s;
        n += 1;
    }
    if let Some(end) = dst.get_mut(n) {
        *end = 0;
    }
}

/// Reads a NUL-terminated UTF-16 string of at most `max` units.
///
/// # Safety
/// `text` is null or points to a NUL-terminated UTF-16 string (or at least `max` units).
pub(crate) unsafe fn read_wstring(text: *const u16, max: usize) -> Option<String> {
    if text.is_null() {
        return None;
    }
    let mut len = 0;
    // SAFETY: the caller guarantees the string is terminated or `max` units long.
    while len < max && unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `len` units were just read.
    String::from_utf16(unsafe { std::slice::from_raw_parts(text, len) }).ok()
}

/// Reads a whole host stream.
pub(crate) fn read_stream(stream: *mut IBStream) -> Option<Vec<u8>> {
    // SAFETY: the host passes a valid stream for the duration of the call, or null.
    let stream = unsafe { ComRef::from_raw(stream) }?;
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let mut read = 0;
        // SAFETY: `chunk` is valid for its length; `read` is a valid out-pointer.
        let result = unsafe {
            stream.read(
                chunk.as_mut_ptr().cast::<c_void>(),
                chunk.len() as i32,
                &raw mut read,
            )
        };
        let n = usize::try_from(read).unwrap_or(0).min(chunk.len());
        out.extend_from_slice(&chunk[..n]);
        if result != kResultOk || n == 0 {
            break;
        }
    }
    Some(out)
}

/// Writes all of `bytes` to a host stream.
pub(crate) fn write_stream(stream: *mut IBStream, bytes: &[u8]) -> tresult {
    // SAFETY: the host passes a valid stream for the duration of the call, or null.
    let Some(stream) = (unsafe { ComRef::from_raw(stream) }) else {
        return kInvalidArgument;
    };
    let mut rest = bytes;
    while !rest.is_empty() {
        let len = rest.len().min(1 << 30);
        let mut written = 0;
        // SAFETY: `rest` is valid for `len` bytes; the stream only reads it.
        let result = unsafe {
            stream.write(
                rest.as_ptr().cast_mut().cast::<c_void>(),
                len as i32,
                &raw mut written,
            )
        };
        let n = usize::try_from(written).unwrap_or(0).min(len);
        if result != kResultOk || n == 0 {
            return kResultFalse;
        }
        rest = &rest[n..];
    }
    kResultOk
}

/// The host context and the peer half of a plug-in.
#[derive(Default)]
pub(crate) struct Link {
    host: Mutex<Option<ComPtr<IHostApplication>>>,
    peer: Mutex<Option<ComPtr<IConnectionPoint>>>,
}

impl std::fmt::Debug for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Link").finish_non_exhaustive()
    }
}

impl Link {
    pub(crate) fn set_host(&self, context: *mut vst3::Steinberg::FUnknown) {
        // SAFETY: the host passes its context (valid for the call) or null; `cast` adds a
        // reference the `ComPtr` owns.
        let host = unsafe { ComRef::from_raw(context) }.and_then(|c| c.cast::<IHostApplication>());
        swap(&self.host, host);
    }

    pub(crate) fn clear(&self) {
        swap(&self.host, None);
        swap(&self.peer, None);
    }

    pub(crate) fn connect(&self, other: *mut IConnectionPoint) -> tresult {
        // SAFETY: the host passes the peer's connection point (valid for the call); `to_com_ptr`
        // adds the reference we keep until `disconnect`.
        let Some(peer) = (unsafe { ComRef::from_raw(other) }) else {
            return kInvalidArgument;
        };
        swap(&self.peer, Some(peer.to_com_ptr()));
        kResultOk
    }

    pub(crate) fn disconnect(&self) -> tresult {
        swap(&self.peer, None);
        kResultOk
    }

    /// Sends message `id` with one integer attribute to the peer (off the audio thread).
    pub(crate) fn send(&self, id: &CStr, attribute: &CStr, value: i64) {
        let host = lock(&self.host).clone();
        let peer = lock(&self.peer).clone();
        let (Some(host), Some(peer)) = (host, peer) else {
            return;
        };
        let mut iid: TUID = IMessage::IID.map(|b| b as c_char);
        let mut obj: *mut c_void = std::ptr::null_mut();
        let iid_ptr: *mut TUID = &raw mut iid;
        // SAFETY: valid class/interface ids and out-pointer; the host returns a message with one
        // reference, which `ComPtr::from_raw` adopts.
        unsafe {
            if host.createInstance(iid_ptr, iid_ptr, &raw mut obj) != kResultOk {
                return;
            }
            let Some(message) = ComPtr::from_raw(obj.cast::<IMessage>()) else {
                return;
            };
            message.setMessageID(id.as_ptr());
            if let Some(attributes) = ComRef::from_raw(message.getAttributes()) {
                attributes.setInt(attribute.as_ptr(), value);
            }
            peer.notify(message.as_ptr());
        }
    }
}

/// The id and integer attribute of a peer message.
pub(crate) fn read_message(message: *mut IMessage, attribute: &CStr) -> Option<(Vec<u8>, i64)> {
    // SAFETY: the peer passes a valid message for the duration of the call, or null; the id is a
    // NUL-terminated string owned by the message.
    unsafe {
        let message = ComRef::from_raw(message)?;
        let id = message.getMessageID();
        if id.is_null() {
            return None;
        }
        let id = CStr::from_ptr(id).to_bytes().to_vec();
        let mut value: i64 = 0;
        if let Some(attributes) = ComRef::from_raw(message.getAttributes()) {
            attributes.getInt(attribute.as_ptr(), &raw mut value);
        }
        Some((id, value))
    }
}

/// Exports plug-in types as a VST3 module: the factory and the module entry points.
///
/// Use it once in a crate with `crate-type = ["cdylib"]`; one module can hold several plug-ins:
///
/// ```
/// # use hyperion_plugin_sdk::*;
/// # macro_rules! plugin { ($name:ident, $id:expr) => {
/// #     struct $name;
/// #     impl Plugin for $name {
/// #         const INFO: PluginInfo = PluginInfo::effect(stringify!($name), class_id(1, 2, 3, $id));
/// #         fn new() -> Self { Self }
/// #         fn params() -> Vec<ParamInfo> { Vec::new() }
/// #         fn prepare(&mut self, _: &Setup, _: &Layout) {}
/// #         fn process(&mut self, _: &mut ProcessContext<'_>) {}
/// #     }
/// # } }
/// # plugin!(MyGain, 4);
/// # plugin!(MyDelay, 5);
/// hyperion_plugin_sdk::export_vst3!(MyGain, MyDelay);
/// ```
#[macro_export]
macro_rules! export_vst3 {
    ($($plugin:ty),+ $(,)?) => {
        static HYPERION_SDK_CLASSES: &[$crate::wrapper::ClassEntry] =
            &[$($crate::wrapper::ClassEntry::of::<$plugin>()),+];

        /// The VST3 factory entry.
        #[unsafe(no_mangle)]
        pub extern "system" fn GetPluginFactory() -> *mut ::core::ffi::c_void {
            $crate::wrapper::get_plugin_factory(HYPERION_SDK_CLASSES)
        }

        /// The Windows module entry.
        #[cfg(target_os = "windows")]
        #[unsafe(no_mangle)]
        pub extern "system" fn InitDll() -> bool {
            true
        }

        /// The Windows module exit.
        #[cfg(target_os = "windows")]
        #[unsafe(no_mangle)]
        pub extern "system" fn ExitDll() -> bool {
            true
        }

        /// The Linux module entry.
        #[cfg(target_os = "linux")]
        #[unsafe(no_mangle)]
        pub extern "system" fn ModuleEntry(_handle: *mut ::core::ffi::c_void) -> bool {
            true
        }

        /// The Linux module exit.
        #[cfg(target_os = "linux")]
        #[unsafe(no_mangle)]
        pub extern "system" fn ModuleExit() -> bool {
            true
        }

        /// The macOS bundle entry.
        #[cfg(target_os = "macos")]
        #[unsafe(no_mangle)]
        pub extern "system" fn bundleEntry(_bundle: *mut ::core::ffi::c_void) -> bool {
            true
        }

        /// The macOS bundle exit.
        #[cfg(target_os = "macos")]
        #[unsafe(no_mangle)]
        pub extern "system" fn bundleExit() -> bool {
            true
        }
    };
}
