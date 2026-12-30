//! COM objects the host hands to VST3 plugins outside the audio thread: the host context
//! (`IHostApplication`), messages and attribute lists for `IConnectionPoint` traffic, memory
//! streams for state, and the component handler that receives edits and restart requests.
//!
//! The plug-in calls these from any thread, often its own (UI, worker) with no shielded plug-in
//! call around them. Each method body runs through [`callback`] (a panic in host code answers
//! with an error code instead of ending the process at the FFI boundary), and memory the plug-in
//! hands in is read and written through [`plugin_memory`] (a bad pointer answers with
//! `kInvalidArgument` instead of a fault in host code).

use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString, c_void};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

use vst3::Steinberg::Vst::{
    IAttributeList, IAttributeListTrait, IComponentHandler, IComponentHandler2,
    IComponentHandler2Trait, IComponentHandlerTrait, IConnectionPoint, IConnectionPointTrait,
    IHostApplication, IHostApplicationTrait, IMessage, IMessageTrait, ParamID, ParamValue,
    RestartFlags_, String128, TChar,
};
use vst3::Steinberg::{
    FIDString, TBool, TUID, int32, int64, kInternalError, kInvalidArgument, kNoInterface,
    kResultFalse, kResultOk, tresult, uint32,
};
use vst3::{Class, ComWrapper, Interface};

use super::util::copy_to_tchar;
use crate::HostEvent;
use crate::param_queue::{ParamSender, QueuedChange};
use crate::wake::WakeSlot;

/// Name reported through `IHostApplication::getName`.
pub(crate) const HOST_NAME: &str = "HyperION";

/// Locks a mutex, recovering from poisoning (plugins may unwind through host callbacks only in
/// pathological cases; the protected data stays structurally valid). Counted as a blocking call
/// inside an RT scope: host callbacks may arrive on the plugin's audio thread.
pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    hyperion_rt::no_alloc::note_blocking_call();
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Runs the body of a call the plug-in makes into the host. A panic in host code comes back as
/// `fallback` instead of unwinding into the plug-in, which would end the process at the FFI
/// boundary. Free on the normal path (real-time safe).
pub(crate) fn callback<R>(fallback: R, body: impl FnOnce() -> R) -> R {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)).unwrap_or(fallback)
}

/// Reads or writes memory the plug-in handed to a host callback inside the crash shield: a bad
/// pointer comes back as `None` instead of a fault in host code. `access` must not own values
/// with a destructor (see [`crate::shield`]): it borrows its buffers. Real-time safe.
pub(crate) fn plugin_memory<R>(access: impl FnMut() -> R) -> Option<R> {
    crate::shield::call(access).ok()
}

/// `true` when the `len` bytes at `data`, given by the plug-in, can be read: touches one byte of
/// every page.
fn readable(data: *const u8, len: usize) -> bool {
    /// The smallest page size of the supported systems.
    const PAGE: usize = 4096;
    let touched = plugin_memory(|| {
        for offset in (0..len).step_by(PAGE).chain(len.checked_sub(1)) {
            // SAFETY: the plug-in's memory, read inside the shield; a bad address faults there.
            unsafe { data.wrapping_add(offset).read_volatile() };
        }
    });
    touched.is_some()
}

/// Reads the 16 bytes behind a `TUID` pointer as a GUID (`None`: null or unreadable).
///
/// # Safety
/// `ptr` must be null or a pointer the plug-in passed for 16 bytes.
unsafe fn read_guid(ptr: *const TUID) -> Option<[u8; 16]> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: the plug-in's pointer, read inside the shield; `TUID` has alignment 1.
    let tuid = plugin_memory(|| unsafe { *ptr })?;
    Some(tuid.map(|b| b as u8))
}

/// Writes `value` through the plug-in's out-pointer; `false` when it is null or not writable.
///
/// # Safety
/// `ptr` must be null or a pointer the plug-in passed for a `T`.
unsafe fn write_out<T: Copy>(ptr: *mut T, value: T) -> bool {
    // SAFETY: the plug-in's pointer, written inside the shield.
    !ptr.is_null() && plugin_memory(|| unsafe { ptr.write_unaligned(value) }).is_some()
}

// ---------------------------------------------------------------------------------------------
// IHostApplication
// ---------------------------------------------------------------------------------------------

/// The host context passed to `IPluginBase::initialize` and `IPluginFactory3::setHostContext`.
#[derive(Debug, Default)]
pub(crate) struct HostServices;

impl Class for HostServices {
    type Interfaces = (IHostApplication,);
}

impl IHostApplicationTrait for HostServices {
    unsafe fn getName(&self, name: *mut String128) -> tresult {
        callback(kInternalError, || {
            let mut text: String128 = [0; 128];
            copy_to_tchar(HOST_NAME, &mut text);
            // SAFETY: the plugin passes a writable `String128` or null.
            if unsafe { write_out(name, text) } {
                kResultOk
            } else {
                kInvalidArgument
            }
        })
    }

    unsafe fn createInstance(
        &self,
        cid: *mut TUID,
        iid: *mut TUID,
        obj: *mut *mut c_void,
    ) -> tresult {
        callback(kInternalError, || {
            // SAFETY: the plugin's out-pointer or null; cleared first, so the object below is
            // only created when it can be handed over.
            if !unsafe { write_out(obj, core::ptr::null_mut()) } {
                return kInvalidArgument;
            }
            // SAFETY: the plugin passes class/interface ids or null.
            let (cid, iid) = unsafe { (read_guid(cid), read_guid(iid)) };
            Self::create(cid, iid, obj)
        })
    }
}

impl HostServices {
    /// `createInstance` once `obj` is known to be writable (and holds null).
    fn create(cid: Option<[u8; 16]>, iid: Option<[u8; 16]>, obj: *mut *mut c_void) -> tresult {
        let created: Option<*mut c_void> = match (cid, iid) {
            (Some(c), Some(i)) if c == IMessage::IID && i == IMessage::IID => {
                ComWrapper::new(PluginMessage::default())
                    .to_com_ptr::<IMessage>()
                    .map(|p| p.into_raw().cast())
            }
            (Some(c), Some(i)) if c == IAttributeList::IID && i == IAttributeList::IID => {
                ComWrapper::new(AttrStore::default())
                    .to_com_ptr::<IAttributeList>()
                    .map(|p| p.into_raw().cast())
            }
            _ => None,
        };
        match created {
            // SAFETY: `obj` was written just before. Should the write fail anyway, the new
            // object leaks (one small allocation) rather than being released while the plug-in
            // might see it.
            Some(ptr) if unsafe { write_out(obj, ptr) } => kResultOk,
            Some(_) => kInvalidArgument,
            None => kNoInterface,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// IMessage / IAttributeList
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum AttrValue {
    Int(i64),
    Float(f64),
    /// UTF-16 including the terminating NUL.
    String(Vec<TChar>),
    Binary(Vec<u8>),
}

/// `IAttributeList` backed by a map (non-RT; used for connection-point messages).
#[derive(Debug, Default)]
pub(crate) struct AttrStore {
    values: Mutex<HashMap<CString, AttrValue>>,
}

impl Class for AttrStore {
    type Interfaces = (IAttributeList,);
}

/// Copies the plug-in's attribute or message id (`None`: null or unreadable).
///
/// # Safety
/// `id` must be null or a pointer the plug-in passed for a NUL-terminated string.
unsafe fn attr_key(id: FIDString) -> Option<CString> {
    if id.is_null() {
        return None;
    }
    // SAFETY: the plug-in's string, measured inside the shield.
    let len = plugin_memory(|| unsafe { CStr::from_ptr(id) }.count_bytes())?;
    let mut bytes = vec![0u8; len];
    let dst = bytes.as_mut_ptr();
    // SAFETY: `len` bytes were readable just now; `bytes` has room for them.
    plugin_memory(|| unsafe { core::ptr::copy_nonoverlapping(id.cast::<u8>(), dst, len) })?;
    // A plug-in that wrote a NUL into the string meanwhile gets no key.
    CString::new(bytes).ok()
}

/// Copies the plug-in's NUL-terminated UTF-16 string, NUL included (`None`: unreadable).
///
/// # Safety
/// `string` must be a non-null pointer the plug-in passed for a NUL-terminated string.
unsafe fn copy_tchar_string(string: *const TChar) -> Option<Vec<TChar>> {
    let len = plugin_memory(|| {
        let mut i = 0usize;
        // SAFETY: the plug-in's string, read inside the shield up to its NUL.
        while unsafe { string.add(i).read_unaligned() } != 0 {
            i += 1;
        }
        i
    })?;
    let mut units: Vec<TChar> = vec![0; len + 1];
    let dst = units.as_mut_ptr();
    // SAFETY: `len` units were readable just now; `units` has room for them (and the NUL).
    plugin_memory(|| unsafe { core::ptr::copy_nonoverlapping(string, dst, len) })?;
    Some(units)
}

impl IAttributeListTrait for AttrStore {
    unsafe fn setInt(&self, id: FIDString, value: int64) -> tresult {
        callback(kInternalError, || {
            // SAFETY: the plugin's attribute id.
            let Some(key) = (unsafe { attr_key(id) }) else {
                return kInvalidArgument;
            };
            lock(&self.values).insert(key, AttrValue::Int(value));
            kResultOk
        })
    }

    unsafe fn getInt(&self, id: FIDString, value: *mut int64) -> tresult {
        callback(kInternalError, || {
            // SAFETY: the plugin's attribute id.
            let Some(key) = (unsafe { attr_key(id) }) else {
                return kInvalidArgument;
            };
            let found = match lock(&self.values).get(&key) {
                Some(AttrValue::Int(v)) => *v,
                _ => return kResultFalse,
            };
            // SAFETY: the plugin's out-pointer.
            if unsafe { write_out(value, found) } {
                kResultOk
            } else {
                kResultFalse
            }
        })
    }

    unsafe fn setFloat(&self, id: FIDString, value: f64) -> tresult {
        callback(kInternalError, || {
            // SAFETY: the plugin's attribute id.
            let Some(key) = (unsafe { attr_key(id) }) else {
                return kInvalidArgument;
            };
            lock(&self.values).insert(key, AttrValue::Float(value));
            kResultOk
        })
    }

    unsafe fn getFloat(&self, id: FIDString, value: *mut f64) -> tresult {
        callback(kInternalError, || {
            // SAFETY: the plugin's attribute id.
            let Some(key) = (unsafe { attr_key(id) }) else {
                return kInvalidArgument;
            };
            let found = match lock(&self.values).get(&key) {
                Some(AttrValue::Float(v)) => *v,
                _ => return kResultFalse,
            };
            // SAFETY: the plugin's out-pointer.
            if unsafe { write_out(value, found) } {
                kResultOk
            } else {
                kResultFalse
            }
        })
    }

    unsafe fn setString(&self, id: FIDString, string: *const TChar) -> tresult {
        callback(kInternalError, || {
            // SAFETY: the plugin's attribute id.
            let Some(key) = (unsafe { attr_key(id) }) else {
                return kInvalidArgument;
            };
            if string.is_null() {
                return kInvalidArgument;
            }
            // SAFETY: the plugin's non-null string.
            let Some(units) = (unsafe { copy_tchar_string(string) }) else {
                return kInvalidArgument;
            };
            lock(&self.values).insert(key, AttrValue::String(units));
            kResultOk
        })
    }

    unsafe fn getString(
        &self,
        id: FIDString,
        string: *mut TChar,
        size_in_bytes: uint32,
    ) -> tresult {
        callback(kInternalError, || {
            // SAFETY: the plugin's attribute id.
            let Some(key) = (unsafe { attr_key(id) }) else {
                return kInvalidArgument;
            };
            let values = lock(&self.values);
            let Some(AttrValue::String(units)) = values.get(&key) else {
                return kResultFalse;
            };
            let capacity = size_in_bytes as usize / core::mem::size_of::<TChar>();
            if string.is_null() || capacity == 0 {
                return kInvalidArgument;
            }
            let n = units.len().min(capacity);
            let src = units.as_ptr();
            // SAFETY: the plugin says `string` has room for `capacity >= n` units; written inside
            // the shield; the regions do not overlap.
            let copied = plugin_memory(|| unsafe {
                core::ptr::copy_nonoverlapping(src, string, n);
                string.add(n - 1).write_unaligned(0);
            });
            if copied.is_some() {
                kResultOk
            } else {
                kInvalidArgument
            }
        })
    }

    unsafe fn setBinary(
        &self,
        id: FIDString,
        data: *const c_void,
        size_in_bytes: uint32,
    ) -> tresult {
        callback(kInternalError, || {
            // SAFETY: the plugin's attribute id.
            let Some(key) = (unsafe { attr_key(id) }) else {
                return kInvalidArgument;
            };
            let mut bytes = Vec::new();
            if size_in_bytes != 0 && !data.is_null() {
                let len = size_in_bytes as usize;
                // A garbage size must not make the host ask for gigabytes.
                if !readable(data.cast::<u8>(), len) {
                    return kInvalidArgument;
                }
                bytes.resize(len, 0u8);
                let dst = bytes.as_mut_ptr();
                // SAFETY: the plugin passes `len` bytes, read inside the shield into a buffer of
                // that size.
                let read = plugin_memory(|| unsafe {
                    core::ptr::copy_nonoverlapping(data.cast::<u8>(), dst, len);
                });
                if read.is_none() {
                    return kInvalidArgument;
                }
            }
            lock(&self.values).insert(key, AttrValue::Binary(bytes));
            kResultOk
        })
    }

    #[allow(
        clippy::cast_possible_truncation,
        reason = "attribute payloads are set through a u32 size, so they always fit"
    )]
    unsafe fn getBinary(
        &self,
        id: FIDString,
        data: *mut *const c_void,
        size_in_bytes: *mut uint32,
    ) -> tresult {
        callback(kInternalError, || {
            // SAFETY: the plugin's attribute id.
            let Some(key) = (unsafe { attr_key(id) }) else {
                return kInvalidArgument;
            };
            if data.is_null() || size_in_bytes.is_null() {
                return kInvalidArgument;
            }
            match lock(&self.values).get(&key) {
                Some(AttrValue::Binary(bytes)) => {
                    // The returned pointer stays valid while the entry is unchanged and the list
                    // alive (the documented VST3 contract).
                    // SAFETY: the plugin's out-pointers, written inside the shield.
                    let written = unsafe {
                        write_out(data, bytes.as_ptr().cast())
                            && write_out(size_in_bytes, bytes.len() as u32)
                    };
                    if written { kResultOk } else { kInvalidArgument }
                }
                _ => kResultFalse,
            }
        })
    }
}

/// `IMessage` created through `IHostApplication::createInstance`.
pub(crate) struct PluginMessage {
    id: Mutex<Option<CString>>,
    attributes: ComWrapper<AttrStore>,
}

impl core::fmt::Debug for PluginMessage {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PluginMessage")
            .field("id", &*lock(&self.id))
            .finish_non_exhaustive()
    }
}

impl Default for PluginMessage {
    fn default() -> Self {
        Self {
            id: Mutex::new(None),
            attributes: ComWrapper::new(AttrStore::default()),
        }
    }
}

impl Class for PluginMessage {
    type Interfaces = (IMessage,);
}

impl IMessageTrait for PluginMessage {
    unsafe fn getMessageID(&self) -> FIDString {
        callback(core::ptr::null(), || {
            lock(&self.id)
                .as_ref()
                .map_or(core::ptr::null(), |id| id.as_ptr())
        })
    }

    unsafe fn setMessageID(&self, id: FIDString) {
        callback((), || {
            // SAFETY: the plugin passes a NUL-terminated id or null.
            let id = unsafe { attr_key(id) };
            *lock(&self.id) = id;
        });
    }

    unsafe fn getAttributes(&self) -> *mut IAttributeList {
        // The returned pointer is borrowed (no addRef), as in the SDK's PluginMessage.
        callback(core::ptr::null_mut(), || {
            self.attributes
                .as_com_ref::<IAttributeList>()
                .map_or(core::ptr::null_mut(), |r| r.as_ptr())
        })
    }
}

// ---------------------------------------------------------------------------------------------
// IComponentHandler
// ---------------------------------------------------------------------------------------------

/// A parameter value travelling between the plugin main thread and the audio thread.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ParamChange {
    /// VST3 parameter id.
    pub id: ParamID,
    /// Normalized value.
    pub value: ParamValue,
}

impl QueuedChange for ParamChange {
    fn param(&self) -> u32 {
        self.id
    }
}

/// A parameter value reported by the audio half to the controller half.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum FromProcessor {
    /// The plugin changed the parameter itself (output parameter change): the host hears about
    /// it as [`HostEvent::ParamChanged`].
    Output(ParamChange),
    /// Host automation reached the processor: the edit controller (and with it the plugin UI)
    /// follows, without a host event.
    Automation(ParamChange),
    /// The plugin reported a value of a parameter the host wrote in the same block (often its
    /// own quantised copy): the edit controller follows, without a host event.
    Echo(ParamChange),
}

/// State shared between the component handler (called by the plugin) and the controller half.
#[derive(Debug)]
pub(crate) struct EditShared {
    /// Events for the host, drained by `PluginController::idle` on the plugin main thread.
    pub events: Mutex<VecDeque<HostEvent>>,
    /// Edits from the plugin UI, delivered to the processor at the next block start.
    pub to_processor: Mutex<ParamSender<ParamChange>>,
    /// Restart flags accumulated since the controller last looked.
    pub restart_flags: AtomicI32,
    /// Host loop waker, called after a request recorded outside `idle`.
    pub waker: WakeSlot,
    /// The processor has work waiting (an editor edit, a controller-to-component message):
    /// `PluginController::editor_wake`, cleared by the engine.
    pub process_wanted: Arc<AtomicBool>,
    /// An edit waits in `to_processor` for a block: `PluginController::host_edit_wake`,
    /// cleared by the engine (a short pass, where `process_wanted` wakes it fully).
    pub host_edit_wake: Arc<AtomicBool>,
}

impl EditShared {
    /// Shared state whose edits go to `to_processor`.
    pub(crate) fn new(to_processor: hyperion_rt::spsc::Producer<ParamChange>) -> Self {
        Self {
            events: Mutex::new(VecDeque::new()),
            to_processor: Mutex::new(ParamSender::new(to_processor)),
            restart_flags: AtomicI32::new(0),
            waker: WakeSlot::default(),
            process_wanted: Arc::new(AtomicBool::new(false)),
            host_edit_wake: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn push_event(&self, event: HostEvent) {
        lock(&self.events).push_back(event);
        self.waker.wake();
    }

    /// `true` when a recorded request or a waiting edit needs `idle`.
    pub(crate) fn pending(&self) -> bool {
        self.restart_flags.load(Ordering::Acquire) != 0
            || !lock(&self.events).is_empty()
            || lock(&self.to_processor).waiting() > 0
    }
}

/// The host's `IConnectionPoint` between the two halves of a split plug-in: each half is
/// connected to a relay that forwards `notify` to the other half (as the Steinberg SDK's hosting
/// helpers do). The relay given to the edit controller raises `wake` on every message, so a
/// resting engine runs the component that has to answer it (a VST3 editor keyboard sends its
/// notes this way).
pub(crate) struct ConnectionRelay {
    /// The half that receives the messages.
    pub peer: vst3::ComPtr<IConnectionPoint>,
    /// Raised before each forwarded message (`None`: no flag, component-to-controller side).
    pub wake: Option<Arc<AtomicBool>>,
}

impl Class for ConnectionRelay {
    type Interfaces = (IConnectionPoint,);
}

impl IConnectionPointTrait for ConnectionRelay {
    unsafe fn connect(&self, _other: *mut IConnectionPoint) -> tresult {
        // The host connects both halves itself; a plug-in has nothing to connect a relay to.
        kResultFalse
    }

    unsafe fn disconnect(&self, _other: *mut IConnectionPoint) -> tresult {
        kResultOk
    }

    unsafe fn notify(&self, message: *mut IMessage) -> tresult {
        callback(kInternalError, || {
            if let Some(wake) = &self.wake {
                wake.store(true, Ordering::Relaxed);
            }
            // SAFETY: `peer` lives as long as the relay; the message is the caller's, valid for
            // the duration of the call, and is handed on unchanged, as a direct connection
            // would pass it.
            unsafe { self.peer.notify(message) }
        })
    }
}

/// `IComponentHandler` + `IComponentHandler2` given to the edit controller.
#[derive(Debug)]
pub(crate) struct EditReceiver {
    pub shared: std::sync::Arc<EditShared>,
}

impl Class for EditReceiver {
    type Interfaces = (IComponentHandler, IComponentHandler2);
}

impl IComponentHandlerTrait for EditReceiver {
    unsafe fn beginEdit(&self, id: ParamID) -> tresult {
        callback(kInternalError, || {
            self.shared
                .push_event(HostEvent::GestureBegin(hyperion_core::ParamId(id)));
            kResultOk
        })
    }

    unsafe fn performEdit(&self, id: ParamID, value_normalized: ParamValue) -> tresult {
        callback(kInternalError, || {
            // A value that is no number is no edit.
            let Some(value_normalized) = crate::reported::normalized(value_normalized) else {
                return kInvalidArgument;
            };
            let change = ParamChange {
                id,
                value: value_normalized,
            };
            // A full queue keeps the edit waiting (coalesced) until the controller's idle.
            lock(&self.shared.to_processor).send(change);
            // The edit waits for the next block; a resting engine runs none without this.
            self.shared.process_wanted.store(true, Ordering::Relaxed);
            self.shared.host_edit_wake.store(true, Ordering::Relaxed);
            self.shared.push_event(HostEvent::ParamChanged(
                hyperion_core::ParamId(id),
                value_normalized,
            ));
            kResultOk
        })
    }

    unsafe fn endEdit(&self, id: ParamID) -> tresult {
        callback(kInternalError, || {
            self.shared
                .push_event(HostEvent::GestureEnd(hyperion_core::ParamId(id)));
            kResultOk
        })
    }

    unsafe fn restartComponent(&self, flags: int32) -> tresult {
        callback(kInternalError, || {
            self.shared.restart_flags.fetch_or(flags, Ordering::AcqRel);
            if flags & RestartFlags_::kLatencyChanged as int32 != 0 {
                self.shared.push_event(HostEvent::LatencyChanged);
            }
            let restart_mask = (RestartFlags_::kReloadComponent
                | RestartFlags_::kIoChanged
                | RestartFlags_::kParamTitlesChanged
                | RestartFlags_::kParamIDMappingChanged
                | RestartFlags_::kMidiCCAssignmentChanged
                | RestartFlags_::kRoutingInfoChanged) as int32;
            if flags & restart_mask != 0 {
                self.shared.push_event(HostEvent::RestartRequested);
            }
            self.shared.waker.wake();
            kResultOk
        })
    }
}

impl IComponentHandler2Trait for EditReceiver {
    unsafe fn setDirty(&self, state: TBool) -> tresult {
        callback(kInternalError, || {
            if state != 0 {
                self.shared.push_event(HostEvent::StateDirty);
            }
            kResultOk
        })
    }

    unsafe fn requestOpenEditor(&self, _name: FIDString) -> tresult {
        kResultFalse
    }

    unsafe fn startGroupEdit(&self) -> tresult {
        kResultOk
    }

    unsafe fn finishGroupEdit(&self) -> tresult {
        kResultOk
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vst3::ComPtr;

    #[test]
    fn attribute_list_round_trips() {
        let list = ComWrapper::new(AttrStore::default());
        let ptr: ComPtr<IAttributeList> = list.to_com_ptr().unwrap();
        let key = c"value";
        let mut out = 0i64;
        let payload = [1u8, 2, 3];
        let mut bin: *const c_void = core::ptr::null();
        let mut size = 0u32;
        // SAFETY: valid keys, buffers and out-pointers.
        unsafe {
            assert_eq!(ptr.setInt(key.as_ptr(), 42), kResultOk);
            assert_eq!(ptr.getInt(key.as_ptr(), &raw mut out), kResultOk);
            assert_eq!(
                ptr.setBinary(c"bin".as_ptr(), payload.as_ptr().cast(), 3),
                kResultOk
            );
            assert_eq!(
                ptr.getBinary(c"bin".as_ptr(), &raw mut bin, &raw mut size),
                kResultOk
            );
            assert_eq!(
                core::slice::from_raw_parts(bin.cast::<u8>(), size as usize),
                &payload
            );
        }
        assert_eq!(out, 42);
    }

    #[test]
    fn host_creates_messages() {
        let host = ComWrapper::new(HostServices);
        let ptr: ComPtr<IHostApplication> = host.to_com_ptr().unwrap();
        let mut cid: TUID = IMessage::IID.map(|b| b as core::ffi::c_char);
        let mut iid = cid;
        let mut obj: *mut c_void = core::ptr::null_mut();
        // SAFETY: valid ids and out-pointer.
        let result = unsafe { ptr.createInstance(&raw mut cid, &raw mut iid, &raw mut obj) };
        assert_eq!(result, kResultOk);
        // SAFETY: `createInstance` returned an owned IMessage reference.
        let message = unsafe { ComPtr::from_raw(obj.cast::<IMessage>()) }.unwrap();
        // SAFETY: valid NUL-terminated id.
        unsafe {
            message.setMessageID(c"ping".as_ptr());
            assert_eq!(CStr::from_ptr(message.getMessageID()), c"ping");
            assert!(!message.getAttributes().is_null());
        }
    }

    /// A plug-in handing bad pointers to the host gets an error code back; the host survives.
    #[test]
    fn bad_plugin_pointers_answer_with_an_error() {
        assert!(std::hint::black_box(crate::shield::PROTECTED));
        let list = ComWrapper::new(AttrStore::default());
        let ptr: ComPtr<IAttributeList> = list.to_com_ptr().unwrap();
        let bad_key = core::ptr::without_provenance::<core::ffi::c_char>(16);
        let host = ComWrapper::new(HostServices);
        let app: ComPtr<IHostApplication> = host.to_com_ptr().unwrap();
        // SAFETY: deliberately unreadable and unwritable pointers; the host must not touch them
        // outside the shield.
        unsafe {
            assert_eq!(ptr.setInt(bad_key, 1), kInvalidArgument);
            assert_eq!(ptr.setInt(c"k".as_ptr(), 1), kResultOk);
            assert_eq!(
                ptr.getInt(c"k".as_ptr(), core::ptr::without_provenance_mut(16)),
                kResultFalse
            );
            assert_eq!(
                ptr.setBinary(c"b".as_ptr(), core::ptr::without_provenance(16), 4),
                kInvalidArgument
            );
            assert_eq!(
                ptr.setString(c"s".as_ptr(), core::ptr::without_provenance(16)),
                kInvalidArgument
            );
            assert_eq!(
                app.getName(core::ptr::without_provenance_mut(16)),
                kInvalidArgument
            );
            assert_eq!(
                app.createInstance(
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    core::ptr::without_provenance_mut(16)
                ),
                kInvalidArgument
            );
        }
    }

    /// An edit whose value is no number is refused; the next good one goes through.
    #[test]
    fn an_edit_that_is_no_number_is_refused() {
        let (to_processor, _edits) = hyperion_rt::spsc::channel(8);
        let shared = Arc::new(EditShared::new(to_processor));
        let receiver = ComWrapper::new(EditReceiver {
            shared: Arc::clone(&shared),
        });
        let ptr: ComPtr<IComponentHandler> = receiver.to_com_ptr().unwrap();
        // SAFETY: plain values to the host's own handler.
        unsafe {
            for bad in [f64::NAN, f64::INFINITY] {
                assert_eq!(ptr.performEdit(3, bad), kInvalidArgument);
            }
            assert!(!shared.pending());
            assert_eq!(ptr.performEdit(3, 7.0), kResultOk);
        }
        let events = lock(&shared.events);
        assert!(
            matches!(
                events.front(),
                Some(HostEvent::ParamChanged(hyperion_core::ParamId(3), v)) if (v - 1.0).abs() < 1e-9
            ),
            "{events:?}"
        );
    }

    /// A size far past the plug-in's data costs an error, not the memory it names: the data is
    /// found unreadable before room is made for it.
    #[cfg(windows)]
    #[test]
    fn a_huge_binary_attribute_is_refused_before_room_is_made() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        use windows_sys::Win32::System::ProcessStatus::{
            K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        const CLAIMED: usize = 1 << 30;
        const REAL: usize = 1 << 16;
        let most_committed = || {
            // SAFETY: a zeroed plain record of its stated size, filled for this process.
            unsafe {
                let mut m: PROCESS_MEMORY_COUNTERS = core::mem::zeroed();
                let size = u32::try_from(size_of::<PROCESS_MEMORY_COUNTERS>()).unwrap();
                assert_ne!(
                    K32GetProcessMemoryInfo(GetCurrentProcess(), &raw mut m, size),
                    0
                );
                m.PeakPagefileUsage
            }
        };
        // SAFETY: address space of `CLAIMED` bytes with only the first `REAL` of them usable, so
        // that nothing else of this process lies behind the data.
        let data = unsafe {
            let base = VirtualAlloc(core::ptr::null(), CLAIMED, MEM_RESERVE, PAGE_READWRITE);
            assert!(!base.is_null());
            let data = VirtualAlloc(base, REAL, MEM_COMMIT, PAGE_READWRITE);
            assert!(!data.is_null());
            data
        };
        let list = ComWrapper::new(AttrStore::default());
        let ptr: ComPtr<IAttributeList> = list.to_com_ptr().unwrap();
        let before = most_committed();
        // SAFETY: a readable start and a wrong size; the host reads it inside the shield.
        unsafe {
            let size = u32::try_from(CLAIMED).unwrap();
            assert_eq!(ptr.setBinary(c"b".as_ptr(), data, size), kInvalidArgument);
            let size = u32::try_from(REAL).unwrap();
            assert_eq!(ptr.setBinary(c"b".as_ptr(), data, size), kResultOk);
        }
        let grown = most_committed() - before;
        assert!(grown < CLAIMED / 4 * 3, "{grown} bytes more were committed");
        // SAFETY: the reservation made above, released once.
        unsafe { VirtualFree(data, 0, MEM_RELEASE) };
    }
}
