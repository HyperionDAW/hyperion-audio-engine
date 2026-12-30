//! The plugin objects of one instance, shared by the processor and controller halves.
//!
//! Creation follows the usual VST3 host sequence: create and initialize the component, find the
//! edit controller (the component itself or a separate class), connect the connection points of
//! separate halves, install the component handler and hand the component state to the
//! controller. Teardown runs in reverse when the last half is dropped.
//!
//! Calls that may fault inside the plugin go through [`Vst3Core::guarded`] (the crash shield).
//! After a fault the core is *poisoned*: no further plugin call is made and teardown leaks every
//! plugin object and the module instead of calling into them (legacy policy).

use core::ffi::c_void;
use core::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::ThreadId;

use vst3::Steinberg::Vst::{
    IAudioProcessor, IAudioProcessorTrait, IComponent, IComponentHandler, IComponentTrait,
    IConnectionPoint, IConnectionPointTrait, IEditController, IEditControllerTrait,
    IHostApplication, IMidiMapping, IMidiMappingTrait, INoteExpressionController,
    INoteExpressionControllerTrait, NoteExpressionTypeIDs_, NoteExpressionTypeInfo, ParamID,
    kNoParamId,
};
use vst3::Steinberg::{FUnknown, IPluginBaseTrait, IPluginFactory, IPluginFactoryTrait, TUID};
use vst3::{ComPtr, ComWrapper, Interface};

use super::events::CONTROLLER_SLOTS;
use super::factory::Vst3ClassInfo;
use super::host::{ConnectionRelay, EditReceiver, HostServices};
use super::module::Vst3Module;
use super::stream::MemoryStream;
use super::util::ok;
use crate::PluginError;
use crate::reported;
use crate::shield::{self, Fault, HOST_POISONED};

/// MIDI channels covered by the controller map.
const MIDI_CHANNELS: usize = 16;

/// Creates an object of class `cid` and queries interface `I`.
pub(crate) fn create_instance<I: Interface>(
    factory: &ComPtr<IPluginFactory>,
    cid: &TUID,
) -> Option<ComPtr<I>> {
    let mut obj: *mut c_void = core::ptr::null_mut();
    // SAFETY: `cid` and the IID are 16-byte ids; `obj` is a valid out-pointer.
    let result =
        unsafe { factory.createInstance(cid.as_ptr(), I::IID.as_ptr().cast(), &raw mut obj) };
    if !ok(result) {
        return None;
    }
    // SAFETY: on success `createInstance` stores an owned reference to an `I`.
    unsafe { ComPtr::from_raw(obj.cast::<I>()) }
}

/// Error for a crash-shield fault while a plug-in instance was being created, e.g.
/// "Some Synth: C++ exception (0xE06D7363) in IComponent::initialize".
fn creation_fault(class: &Vst3ClassInfo, what: &str, fault: Fault) -> PluginError {
    // An ordinary scan worker ends here: the scanner must see the crash.
    crate::scan::end_worker_on_fault(&fault);
    let detail = if fault.code == 0xE06D_7363 {
        shield::cpp_exception_detail().map_or_else(String::new, |d| format!(" [{d}]"))
    } else {
        String::new()
    };
    PluginError::Crashed(format!("{}: {fault}{detail} in {what}", class.name))
}

/// Lets a plug-in object go inside the crash shield: the release may run its destructor.
fn release_shielded<T>(object: T) -> Result<(), Fault> {
    let mut object = ManuallyDrop::new(object);
    // SAFETY: the closure runs at most once (`shield::call` never repeats it) and nothing uses
    // the object afterwards; after a fault it stays leaked.
    shield::call(|| unsafe { ManuallyDrop::drop(&mut object) })
}

/// `FUnknown` pointer of the host context.
pub(crate) fn host_unknown(host: &ComWrapper<HostServices>) -> *mut FUnknown {
    host.as_com_ref::<IHostApplication>()
        .map_or(core::ptr::null_mut(), |r| r.as_ptr().cast::<FUnknown>())
}

/// The connection points of a split plug-in and the host relays between them.
pub(crate) struct Connection {
    /// The component's point.
    component: ComPtr<IConnectionPoint>,
    /// The edit controller's point.
    edit: ComPtr<IConnectionPoint>,
    /// Given to the component: forwards to the controller.
    to_edit: ComWrapper<ConnectionRelay>,
    /// Given to the controller: forwards to the component and raises the editor wake.
    to_component: ComWrapper<ConnectionRelay>,
}

impl Connection {
    fn new(
        component: ComPtr<IConnectionPoint>,
        edit: ComPtr<IConnectionPoint>,
        wake: Option<Arc<AtomicBool>>,
    ) -> Self {
        Self {
            to_edit: ComWrapper::new(ConnectionRelay {
                peer: edit.clone(),
                wake: None,
            }),
            to_component: ComWrapper::new(ConnectionRelay {
                peer: component.clone(),
                wake,
            }),
            component,
            edit,
        }
    }
}

/// Objects of one plugin instance.
///
/// Plugin objects are `ManuallyDrop` so that teardown controls their order and can leak them when
/// the instance is poisoned.
pub(crate) struct Vst3Core {
    /// The audio component.
    pub component: ManuallyDrop<ComPtr<IComponent>>,
    /// The component's audio processor interface.
    pub audio: ManuallyDrop<ComPtr<IAudioProcessor>>,
    /// The edit controller (the component itself or a separate object).
    pub controller: ManuallyDrop<Option<ComPtr<IEditController>>>,
    /// `true` when the controller is a separate object that this core initialized.
    separate_controller: bool,
    /// Connection of separate halves, each connected to a relay that forwards to the other.
    connection: ManuallyDrop<Option<Connection>>,
    /// Component handler installed on the controller (kept alive here).
    handler: ManuallyDrop<Option<ComWrapper<EditReceiver>>>,
    /// Latency reported by the plugin (frames), refreshed on prepare and on `kLatencyChanged`.
    pub latency: AtomicU32,
    /// Tail reported by the plugin (`getTailSamples`).
    pub tail: AtomicU32,
    /// `IComponent::setActive(true)` is in effect.
    pub active: Arc<AtomicBool>,
    /// `IAudioProcessor::setProcessing(true)` is in effect.
    pub processing: AtomicBool,
    /// The controller asked for a DSP reset at the next block (`request_reset`).
    pub reset_requested: AtomicBool,
    /// A parameter message for the controller did not fit its queue (written by the audio half,
    /// taken by `idle`, which then reports `HostEvent::ParamValuesChanged`).
    pub notices_lost: AtomicBool,
    /// Input events that did not fit their block (`dropped_event_count`).
    pub dropped_events: core::sync::atomic::AtomicU64,
    /// Edits the processor has taken from the controller's queue and handed to the plug-in
    /// in a completed block (compared with the queue's pushed count to tell edits in flight).
    pub delivered: core::sync::atomic::AtomicU64,
    /// `IMidiMapping` table: `channel * CONTROLLER_SLOTS + controller` -> parameter id.
    pub midi_map: Box<[AtomicU32]>,
    /// The controller offers the tuning note expression (`INoteExpressionController`,
    /// `kTuningTypeID`) on event bus 0, channel 0: per-note pitch goes as note expressions.
    pub note_tuning: AtomicBool,
    /// Host context handed to the plugin.
    host: ManuallyDrop<ComWrapper<HostServices>>,
    /// The module; dropped after every plugin object.
    module: ManuallyDrop<Arc<Vst3Module>>,
    /// Thread that created the instance (the plugin main thread).
    owner: ThreadId,
    /// Exception code of the fault that poisoned the instance (0: healthy).
    fault: AtomicU32,
    /// Set once a guarded call faulted.
    poisoned: AtomicBool,
}

impl core::fmt::Debug for Vst3Core {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Vst3Core")
            .field("module", &self.module)
            .field("separate_controller", &self.separate_controller)
            .field("active", &self.active)
            .finish_non_exhaustive()
    }
}

impl Vst3Core {
    /// Creates and initializes the component and controller of `class`.
    pub(crate) fn create(
        module: Arc<Vst3Module>,
        class: &Vst3ClassInfo,
        host: &ComWrapper<HostServices>,
        handler: Option<ComWrapper<EditReceiver>>,
    ) -> Result<Self, PluginError> {
        // What a plug-in that faulted mid-call leaves behind is never called again, not even
        // `release`, and its code stays loaded (as for a poisoned instance).
        let crashed = |module: Arc<Vst3Module>, what: &str, fault: Fault| {
            core::mem::forget(module);
            Err(creation_fault(class, what, fault))
        };
        let step = crate::load_timing::step("component create");
        let component =
            match shield::call(|| create_instance::<IComponent>(module.factory(), &class.cid)) {
                Ok(Some(component)) => component,
                Ok(None) => {
                    return Err(PluginError::NotFound(format!(
                        "cannot create {}",
                        class.name
                    )));
                }
                Err(fault) => return crashed(module, "creating the component", fault),
            };
        drop(step);
        let context = host_unknown(host);
        let step = crate::load_timing::step("component initialize");
        let initialized = match shield::call(|| {
            // SAFETY: freshly created component; the host context outlives it.
            ok(unsafe { component.initialize(context) })
        }) {
            Ok(initialized) => initialized,
            Err(fault) => {
                core::mem::forget(component);
                return crashed(module, "IComponent::initialize", fault);
            }
        };
        drop(step);
        if !initialized {
            if let Err(fault) = release_shielded(component) {
                return crashed(module, "releasing the component", fault);
            }
            return Err(PluginError::Rejected(format!(
                "{}: IComponent::initialize failed",
                class.name
            )));
        }
        let audio = match shield::call(|| component.cast::<IAudioProcessor>()) {
            Ok(audio) => audio,
            Err(fault) => {
                core::mem::forget(component);
                return crashed(module, "IComponent::queryInterface", fault);
            }
        };
        let Some(audio) = audio else {
            let mut component = ManuallyDrop::new(component);
            // SAFETY: `terminate` is balanced with the successful `initialize` above; the
            // component is dropped once and not used again (leaked after a fault).
            let ended = shield::call(|| unsafe {
                component.terminate();
                ManuallyDrop::drop(&mut component);
            });
            if let Err(fault) = ended {
                return crashed(module, "IComponent::terminate", fault);
            }
            return Err(PluginError::Rejected(format!(
                "{}: no IAudioProcessor",
                class.name
            )));
        };
        let mut core = Self {
            component: ManuallyDrop::new(component),
            audio: ManuallyDrop::new(audio),
            controller: ManuallyDrop::new(None),
            separate_controller: false,
            connection: ManuallyDrop::new(None),
            handler: ManuallyDrop::new(None),
            latency: AtomicU32::new(0),
            tail: AtomicU32::new(0),
            active: Arc::new(AtomicBool::new(false)),
            processing: AtomicBool::new(false),
            reset_requested: AtomicBool::new(false),
            notices_lost: AtomicBool::new(false),
            dropped_events: core::sync::atomic::AtomicU64::new(0),
            delivered: core::sync::atomic::AtomicU64::new(0),
            midi_map: (0..MIDI_CHANNELS * CONTROLLER_SLOTS)
                .map(|_| AtomicU32::new(kNoParamId))
                .collect(),
            note_tuning: AtomicBool::new(false),
            host: ManuallyDrop::new(host.clone()),
            module: ManuallyDrop::new(module),
            owner: std::thread::current().id(),
            fault: AtomicU32::new(0),
            poisoned: AtomicBool::new(false),
        };
        let step = crate::load_timing::step("controller create+initialize+connect");
        let wake = handler
            .as_ref()
            .map(|handler| Arc::clone(&handler.shared.process_wanted));
        core.attach_controller(context, wake);
        drop(step);
        if let Some(fault) = core.fault() {
            // Dropping a poisoned core calls nothing in the plug-in.
            return Err(creation_fault(class, "creating the edit controller", fault));
        }
        let step = crate::load_timing::step("component handler");
        if let (Some(controller), Some(handler)) = (core.controller.as_ref(), handler) {
            let set = handler
                .as_com_ref::<IComponentHandler>()
                .map_or(Ok(()), |ptr| {
                    core.creating(class, "IEditController::setComponentHandler", || {
                        // SAFETY: the handler is kept alive by `core.handler` until teardown.
                        unsafe { controller.setComponentHandler(ptr.as_ptr()) };
                    })
                });
            // Kept after a fault too (leaked with the instance): the plug-in may hold it.
            *core.handler = Some(handler);
            set?;
        }
        drop(step);
        let step = crate::load_timing::step("controller sync");
        core.creating(class, "handing the state to the controller", || {
            core.sync_controller();
        })?;
        drop(step);
        let step = crate::load_timing::step("midi map");
        core.creating(class, "reading the MIDI map", || core.rebuild_midi_map())?;
        drop(step);
        Ok(core)
    }

    /// [`guarded`](Self::guarded) for a step (`what`) of making an instance of `class`: a fault
    /// is the error the creation ends with. The poisoned core then leaks what the plug-in made.
    pub(crate) fn creating<R>(
        &self,
        class: &Vst3ClassInfo,
        what: &str,
        f: impl FnMut() -> R,
    ) -> Result<R, PluginError> {
        self.guarded(f).ok_or_else(|| {
            let fault = self.fault().unwrap_or(Fault {
                code: HOST_POISONED,
            });
            creation_fault(class, what, fault)
        })
    }

    fn attach_controller(&mut self, context: *mut FUnknown, wake: Option<Arc<AtomicBool>>) {
        // A fault in any of these calls poisons the instance, which `create` reports.
        let Some(own) = self.guarded(|| self.component.cast::<IEditController>()) else {
            return;
        };
        if own.is_some() {
            *self.controller = own;
            return;
        }
        let mut cid: TUID = [0; 16];
        // SAFETY: valid out-pointer.
        let named =
            self.guarded(|| ok(unsafe { self.component.getControllerClassId(&raw mut cid) }));
        if named != Some(true) || cid == [0; 16] {
            return;
        }
        let created =
            self.guarded(|| create_instance::<IEditController>(self.module.factory(), &cid));
        let Some(Some(controller)) = created else {
            return;
        };
        let initialized = shield::call(|| {
            // SAFETY: freshly created controller; the host context outlives it.
            ok(unsafe { controller.initialize(context) })
        });
        match initialized {
            Ok(true) => {}
            Ok(false) => {
                if let Err(fault) = release_shielded(controller) {
                    self.poison(fault);
                }
                return;
            }
            Err(fault) => {
                // Never called again, not even `release`.
                core::mem::forget(controller);
                self.poison(fault);
                return;
            }
        }
        // Every step of this counts references in the plug-in.
        let points = self.guarded(|| {
            let points = (
                self.component.cast::<IConnectionPoint>(),
                controller.cast::<IConnectionPoint>(),
            );
            let (Some(component), Some(edit)) = points else {
                return None;
            };
            Some(Connection::new(component, edit, wake.clone()))
        });
        let Some(points) = points else {
            core::mem::forget(controller);
            return;
        };
        if let Some(connection) = points {
            if let (Some(to_edit), Some(to_component)) = (
                connection.to_edit.as_com_ref::<IConnectionPoint>(),
                connection.to_component.as_com_ref::<IConnectionPoint>(),
            ) {
                let connected = shield::call(|| {
                    // SAFETY: the relays and the points stay alive in `self.connection` until
                    // `disconnect` in `teardown`; each half gets the relay to the other.
                    unsafe {
                        connection.component.connect(to_edit.as_ptr());
                        connection.edit.connect(to_component.as_ptr());
                    }
                });
                if let Err(fault) = connected {
                    // Kept (leaked with the instance): a half may hold a relay already.
                    *self.connection = Some(connection);
                    core::mem::forget(controller);
                    self.poison(fault);
                    return;
                }
            }
            *self.connection = Some(connection);
        }
        *self.controller = Some(controller);
        self.separate_controller = true;
    }

    /// Debug check of the threading rule for life-cycle calls (`prepare`, `release`, drop): they
    /// happen on the thread that created the instance.
    pub(crate) fn check_main_thread(&self, what: &str) {
        if !std::thread::panicking() {
            debug_assert_eq!(
                std::thread::current().id(),
                self.owner,
                "VST3 {what} called off the plugin main thread"
            );
        }
    }

    /// `true` once a guarded call faulted; the plugin is never called again.
    pub(crate) fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire)
    }

    /// The fault that poisoned the instance.
    pub(crate) fn fault(&self) -> Option<Fault> {
        self.is_poisoned().then(|| Fault {
            code: self.fault.load(Ordering::Acquire),
        })
    }

    /// Marks the instance poisoned by `fault` (real-time safe).
    pub(crate) fn poison(&self, fault: Fault) {
        self.fault.store(fault.code, Ordering::Release);
        self.poisoned.store(true, Ordering::Release);
    }

    /// Runs a plugin call inside the crash shield. `None` when the instance is already poisoned
    /// (the call is skipped) or the call faulted (the instance becomes poisoned). Real-time safe.
    pub(crate) fn guarded<R>(&self, f: impl FnMut() -> R) -> Option<R> {
        if self.is_poisoned() {
            return None;
        }
        match shield::call(f) {
            Ok(value) => Some(value),
            Err(fault) => {
                self.poison(fault);
                None
            }
        }
    }

    /// Hands the component state to the controller (`setComponentState`).
    pub(crate) fn sync_controller(&self) {
        let Some(controller) = self.controller.as_ref() else {
            return;
        };
        let stream = MemoryStream::default();
        let ptr = stream.as_ptr();
        // SAFETY: the stream lives for both calls.
        unsafe {
            if ok(self.component.getState(ptr)) {
                stream.rewind();
                controller.setComponentState(ptr);
            }
        }
    }

    /// Re-reads the `IMidiMapping` assignments (main thread).
    pub(crate) fn rebuild_midi_map(&self) {
        let mapping = self
            .controller
            .as_ref()
            .and_then(|c| c.cast::<IMidiMapping>());
        for (slot, entry) in self.midi_map.iter().enumerate() {
            let mut id: ParamID = kNoParamId;
            if let Some(mapping) = &mapping {
                let channel = i16::try_from(slot / CONTROLLER_SLOTS).unwrap_or(0);
                let number = i16::try_from(slot % CONTROLLER_SLOTS).unwrap_or(0);
                // SAFETY: valid out-pointer; bus 0, channel 0..=15, controller 0..=130.
                if !ok(unsafe {
                    mapping.getMidiControllerAssignment(0, channel, number, &raw mut id)
                }) {
                    id = kNoParamId;
                }
            }
            entry.store(id, Ordering::Relaxed);
        }
        self.note_tuning
            .store(self.offers_note_tuning(), Ordering::Relaxed);
    }

    /// The controller lists `kTuningTypeID` among its note expressions (main thread).
    fn offers_note_tuning(&self) -> bool {
        let Some(expressions) = self
            .controller
            .as_ref()
            .and_then(|c| c.cast::<INoteExpressionController>())
        else {
            return false;
        };
        // SAFETY: plain query on an initialized controller; bus 0, channel 0.
        let count = unsafe { expressions.getNoteExpressionCount(0, 0) };
        (0..count.clamp(0, 1024)).any(|index| {
            // SAFETY: a plain C struct of integers, floats and UTF-16 arrays: all zero is valid.
            let mut info: NoteExpressionTypeInfo = unsafe { core::mem::zeroed() };
            // SAFETY: valid out-pointer; index is below the count the plug-in reported.
            let found = unsafe { expressions.getNoteExpressionInfo(0, 0, index, &raw mut info) };
            ok(found) && info.typeId == NoteExpressionTypeIDs_::kTuningTypeID
        })
    }

    /// Parameter mapped to a MIDI controller, if any (real-time safe).
    pub(crate) fn midi_param(&self, channel: u8, number: usize) -> Option<ParamID> {
        let slot = usize::from(channel & 0x0f) * CONTROLLER_SLOTS + number;
        let id = self.midi_map.get(slot)?.load(Ordering::Relaxed);
        (id != kNoParamId).then_some(id)
    }

    /// Re-reads latency and tail from the plugin.
    pub(crate) fn refresh_latency_and_tail(&self) {
        // SAFETY: plain queries on an initialized processor.
        let values = self
            .guarded(|| unsafe { (self.audio.getLatencySamples(), self.audio.getTailSamples()) });
        if let Some((latency, tail)) = values {
            self.latency
                .store(latency.min(reported::MAX_LATENCY), Ordering::Release);
            self.tail.store(tail, Ordering::Release);
        }
    }

    /// `setProcessing(false)` + `setActive(false)` where in effect (skipped once poisoned).
    pub(crate) fn deactivate(&self) {
        if self.processing.swap(false, Ordering::AcqRel) {
            // SAFETY: balanced with `setProcessing(true)`.
            self.guarded(|| unsafe { self.audio.setProcessing(0) });
        }
        if self.active.swap(false, Ordering::AcqRel) {
            // SAFETY: balanced with `setActive(true)`.
            self.guarded(|| unsafe { self.component.setActive(0) });
        }
    }

    /// `true` when the controller is a separate object.
    pub(crate) fn has_separate_controller(&self) -> bool {
        self.separate_controller
    }

    /// Path of the module the instance came from.
    pub(crate) fn module(&self) -> &Arc<Vst3Module> {
        &self.module
    }
}

impl Drop for Vst3Core {
    fn drop(&mut self) {
        let _step = crate::load_timing::step("instance teardown");
        self.check_main_thread("teardown");
        let _inside =
            crate::crash_marker::inside(crate::PluginFormatKind::Vst3, self.module.path(), "");
        {
            let _step = crate::load_timing::step("teardown deactivate");
            self.deactivate();
        }
        self.teardown();
        if self.is_poisoned() {
            // Poisoned: the plugin objects, the host objects they may still reference and the
            // module stay alive for the rest of the process (legacy policy). The fields are
            // `ManuallyDrop`, so leaving them alone leaks them.
            return;
        }
        // The final releases run the plug-in's destructors, so they are shielded too. Each one
        // is its own timing step (which call of a teardown takes the time).
        let objects = crate::shield::call(|| {
            // SAFETY: the closure runs once (`shield::call` never repeats it) and each plug-in
            // object is dropped once in it; after a fault part way none is touched again.
            unsafe {
                {
                    let _step = crate::load_timing::step("teardown connection release");
                    ManuallyDrop::drop(&mut self.connection);
                }
                {
                    let _step = crate::load_timing::step("teardown controller release");
                    ManuallyDrop::drop(&mut self.controller);
                }
                {
                    let _step = crate::load_timing::step("teardown processor release");
                    ManuallyDrop::drop(&mut self.audio);
                }
                let _step = crate::load_timing::step("teardown component release");
                ManuallyDrop::drop(&mut self.component);
            }
        });
        if let Err(fault) = objects {
            // An ordinary scan worker ends here, as before the releases were shielded.
            crate::scan::end_worker_on_fault(&fault);
            // A destructor faulted: the objects not yet released, the host objects they may
            // reference and the module stay alive, as for a poisoned instance.
            self.poison(fault);
            return;
        }
        // SAFETY: the host objects are dropped exactly once, after the plug-in objects released
        // their references to them; the module goes last.
        unsafe {
            ManuallyDrop::drop(&mut self.handler);
            ManuallyDrop::drop(&mut self.host);
            let _step = crate::load_timing::step("teardown module release");
            ManuallyDrop::drop(&mut self.module);
        }
    }
}

impl Vst3Core {
    /// Disconnects and terminates the plugin objects; every call is guarded, so nothing is
    /// called once the instance is poisoned.
    fn teardown(&self) {
        let step = crate::load_timing::step("teardown disconnect");
        if let Some(connection) = self.connection.as_ref()
            && let (Some(to_edit), Some(to_component)) = (
                connection.to_edit.as_com_ref::<IConnectionPoint>(),
                connection.to_component.as_com_ref::<IConnectionPoint>(),
            )
        {
            // SAFETY: each half was connected to these relays in `attach_controller`.
            self.guarded(|| unsafe {
                connection.component.disconnect(to_edit.as_ptr());
                connection.edit.disconnect(to_component.as_ptr());
            });
        }
        drop(step);
        if let Some(controller) = self.controller.as_ref() {
            // SAFETY: clearing the handler before teardown, as hosts do.
            self.guarded(|| unsafe { controller.setComponentHandler(core::ptr::null_mut()) });
            if self.separate_controller {
                let _step = crate::load_timing::step("teardown controller terminate");
                // SAFETY: a separate controller was initialized by us and is terminated once.
                self.guarded(|| unsafe { controller.terminate() });
            }
        }
        let _step = crate::load_timing::step("teardown component terminate");
        // SAFETY: balanced with the successful `initialize` in `create`.
        self.guarded(|| unsafe { self.component.terminate() });
    }
}
