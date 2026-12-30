//! A `lilv` plug-in instance behind [`RawPlugin`] (Linux, `lv2-lilv`): the descriptor calls,
//! the worker interface and the worker thread, and the instance's state through `lilv`.
//!
//! The descriptor functions are called through the `LV2_Descriptor` the instance carries (the
//! `lilv_instance_*` helpers are inline functions in the C header, not exported). The world,
//! the host features and the worker thread outlive the plug-in handle: dropping the shared
//! instance (the processor's [`LilvInstance`] and the controller's state both hold it) stops and
//! joins the worker thread first, then frees the instance, then lets the features and the world
//! go.

use core::ffi::{CStr, c_char, c_void};
use std::ffi::CString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::atom::{ATOM_CHUNK, ATOM_SEQUENCE, MIDI_EVENT};
use super::controller::{Lv2Controller, StateIo};
use super::lilv::LilvWorld;
use super::options::OptionsFeature;
use super::ports::{ControlBank, ControlPort, ControlValues, PortPlan};
use super::processor::{ATOM_BUFFER_BYTES, AtomIds, Lv2Processor, RawPlugin, RunGate};
use super::urid::{UridFeatures, process_map};
use super::worker::{ScheduleFeature, ScheduleKeep, WORKER_INTERFACE, WorkerSide, queues};
use super::x11_ui::X11UiFactory;
use super::{Feature, descriptor};
use crate::PluginError;

/// `LV2_Descriptor`.
#[repr(C)]
struct Descriptor {
    uri: *const c_char,
    instantiate: *const c_void,
    connect_port: Option<unsafe extern "C" fn(*mut c_void, u32, *mut c_void)>,
    activate: Option<unsafe extern "C" fn(*mut c_void)>,
    run: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    deactivate: Option<unsafe extern "C" fn(*mut c_void)>,
    cleanup: *const c_void,
    extension_data: Option<unsafe extern "C" fn(*const c_char) -> *const c_void>,
}

/// `LilvInstance` (the public struct of `lilv.h`).
#[repr(C)]
pub(crate) struct RawInstance {
    descriptor: *const Descriptor,
    handle: *mut c_void,
    pimpl: *mut c_void,
}

type RespondFn = unsafe extern "C" fn(*mut c_void, u32, *const c_void) -> u32;

/// `LV2_Worker_Interface`.
#[repr(C)]
struct WorkerInterface {
    work: Option<
        unsafe extern "C" fn(*mut c_void, RespondFn, *mut c_void, u32, *const c_void) -> u32,
    >,
    work_response: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void) -> u32>,
    end_run: Option<unsafe extern "C" fn(*mut c_void) -> u32>,
}

#[link(name = "lilv-0")]
unsafe extern "C" {
    fn lilv_instance_free(instance: *mut RawInstance);
}

/// Largest worker request the worker thread hands on in one piece.
const REQUEST_BYTES: usize = 4096;

unsafe extern "C" fn respond_entry(handle: *mut c_void, size: u32, data: *const c_void) -> u32 {
    if handle.is_null() || (data.is_null() && size > 0) {
        return super::worker::STATUS_ERR_UNKNOWN;
    }
    // SAFETY: `handle` is the worker thread's `WorkerSide`, passed to `work` on that thread and
    // used only during that call; `data` holds `size` bytes.
    unsafe {
        let side = &mut *handle.cast::<WorkerSide>();
        let bytes = if size == 0 {
            &[][..]
        } else {
            core::slice::from_raw_parts(data.cast::<u8>(), size as usize)
        };
        side.respond(bytes)
    }
}

/// Plug-in handle and worker interface, shared with the worker thread.
#[derive(Clone, Copy)]
struct WorkTarget {
    handle: *mut c_void,
    interface: *const WorkerInterface,
}

// SAFETY: the LV2 worker contract lets `work` run on a host thread concurrently with `run`;
// the handle and the interface stay valid until the instance is freed, which happens only
// after the worker thread is joined.
unsafe impl Send for WorkTarget {}

/// A live `lilv` instance with the features it was created with, shared by the processor
/// ([`LilvInstance`]) and the controller's state calls (`LilvState`); the last one frees it.
pub(crate) struct Core {
    raw: *mut RawInstance,
    worker_interface: *const WorkerInterface,
    stop: Arc<AtomicBool>,
    worker_thread: Option<JoinHandle<()>>,
    /// Held while the plug-in's `work` or a state call runs: those two must not overlap.
    working: Arc<Mutex<()>>,
    features: FeatureSet,
    world: Arc<LilvWorld>,
}

/// The host features of one instance and the list handed to `lilv_plugin_instantiate`; kept
/// for the instance's life (some plug-ins keep the feature pointers).
pub(crate) struct FeatureSet {
    urid: Box<UridFeatures>,
    _options: Box<OptionsFeature>,
    /// The schedule feature's record: the processor that owns the feature may go first.
    _schedule: ScheduleKeep,
    _records: Box<[Feature]>,
    list: Vec<*const Feature>,
}

impl FeatureSet {
    /// The records of `urid`, `options`, the worker's `schedule` feature and the extra ones.
    fn new(
        urid: Box<UridFeatures>,
        options: Box<OptionsFeature>,
        schedule: &ScheduleFeature,
        extra: &[Feature],
    ) -> Self {
        let records: Box<[Feature]> = urid
            .features()
            .into_iter()
            .chain([options.feature(), schedule.feature()])
            .chain(extra.iter().copied())
            .collect();
        let list = feature_list(&records);
        Self {
            urid,
            _options: options,
            _schedule: schedule.keep(),
            _records: records,
            list,
        }
    }
}

impl core::fmt::Debug for Core {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Core")
            .field("worker", &self.worker_thread.is_some())
            .finish_non_exhaustive()
    }
}

// SAFETY: the raw pointers are owned by this value. The audio thread calls the plug-in through
// `LilvInstance` and the main thread through `LilvState` only inside `RunGate::exclusive`, so
// the two never call it at the same time; the worker thread runs `work`, which the LV2 worker
// contract allows concurrently with `run`.
unsafe impl Send for Core {}
// SAFETY: see `Send`.
unsafe impl Sync for Core {}

impl Core {
    /// Wraps `raw`, created by `world` with the given features (and, when the plug-in has a
    /// worker interface, the `worker:schedule` feature whose worker side is `worker`).
    ///
    /// # Safety
    /// `raw` must be a live instance from `lilv_plugin_instantiate` of `world`, created with
    /// the list of `features` (and the schedule feature of `worker`'s audio side).
    pub(crate) unsafe fn new(
        raw: *mut RawInstance,
        world: Arc<LilvWorld>,
        features: FeatureSet,
        worker: Option<WorkerSide>,
    ) -> Result<Self, PluginError> {
        if raw.is_null() {
            return Err(PluginError::LoadFailed(
                "lilv could not create the plug-in".to_owned(),
            ));
        }
        // SAFETY: a live instance (the caller's contract); `extension_data` takes a static URI.
        let interface = unsafe {
            let descriptor = &*(*raw).descriptor;
            descriptor
                .extension_data
                .map_or(core::ptr::null(), |f| f(WORKER_INTERFACE.as_ptr()))
                .cast::<WorkerInterface>()
        };
        let stop = Arc::new(AtomicBool::new(false));
        let working = Arc::new(Mutex::new(()));
        let worker_thread = match (worker, interface.is_null()) {
            (Some(side), false) => {
                // SAFETY: a live instance (the caller's contract).
                let handle = unsafe { (*raw).handle };
                let target = WorkTarget { handle, interface };
                let stop = Arc::clone(&stop);
                let working = Arc::clone(&working);
                let spawned = std::thread::Builder::new()
                    .name("lv2 worker".to_owned())
                    .spawn(move || work_loop(target, side, &stop, &working));
                match spawned {
                    Ok(thread) => Some(thread),
                    Err(e) => {
                        // SAFETY: nothing else uses the instance yet.
                        unsafe { lilv_instance_free(raw) };
                        return Err(PluginError::LoadFailed(format!("lv2 worker thread: {e}")));
                    }
                }
            }
            _ => None,
        };
        Ok(Self {
            raw,
            worker_interface: interface,
            stop,
            worker_thread,
            working,
            features,
            world,
        })
    }

    fn descriptor(&self) -> &Descriptor {
        // SAFETY: the descriptor belongs to the loaded library, alive while the instance is.
        unsafe { &*(*self.raw).descriptor }
    }

    fn handle(&self) -> *mut c_void {
        // SAFETY: a live instance.
        unsafe { (*self.raw).handle }
    }

    /// The plug-in's `LV2_Handle`, for the UI's `instance-access`.
    pub(crate) fn plugin_handle(&self) -> *mut c_void {
        self.handle()
    }

    /// The URID map and unmap features the instance was created with.
    pub(crate) fn urid_features(&self) -> [Feature; 2] {
        self.features.urid.features()
    }

    /// The plug-in's URI as its descriptor states it.
    fn uri(&self) -> String {
        let uri = self.descriptor().uri;
        if uri.is_null() {
            return String::new();
        }
        // SAFETY: a NUL-terminated string of the descriptor.
        unsafe { CStr::from_ptr(uri) }
            .to_string_lossy()
            .into_owned()
    }

    fn worker(&self) -> Option<&WorkerInterface> {
        // SAFETY: returned by the plug-in's `extension_data`, valid while it is loaded.
        (!self.worker_interface.is_null()).then(|| unsafe { &*self.worker_interface })
    }
}

/// Runs the plug-in's `work` for each request until told to stop.
fn work_loop(target: WorkTarget, mut side: WorkerSide, stop: &AtomicBool, working: &Mutex<()>) {
    let mut buffer = vec![0u8; REQUEST_BYTES];
    // SAFETY: the interface stays valid until this thread is joined.
    let Some(work) = (unsafe { &*target.interface }).work else {
        return;
    };
    while !stop.load(Ordering::Acquire) {
        let Some(n) = side.next_request(&mut buffer) else {
            std::thread::sleep(Duration::from_millis(1));
            continue;
        };
        let respond_handle = core::ptr::from_mut(&mut side).cast::<c_void>();
        // Not while the main thread saves or loads the plug-in's state.
        let _working = working.lock();
        // SAFETY: the LV2 worker contract: `work` runs on this host thread with the request
        // bytes and a respond function whose handle is this thread's worker side.
        let _status = unsafe {
            work(
                target.handle,
                respond_entry,
                respond_handle,
                u32::try_from(n).unwrap_or(0),
                buffer.as_ptr().cast(),
            )
        };
    }
}

/// The processor's handle on a [`Core`].
#[derive(Debug)]
pub struct LilvInstance {
    core: Arc<Core>,
}

impl LilvInstance {
    fn descriptor(&self) -> &Descriptor {
        self.core.descriptor()
    }

    fn handle(&self) -> *mut c_void {
        self.core.handle()
    }

    fn worker(&self) -> Option<&WorkerInterface> {
        self.core.worker()
    }

    /// The plug-in's URI as its descriptor states it.
    #[must_use]
    pub fn uri(&self) -> String {
        self.core.uri()
    }
}

impl RawPlugin for LilvInstance {
    unsafe fn connect_port(&mut self, index: u32, data: *mut c_void) {
        if let Some(f) = self.descriptor().connect_port {
            // SAFETY: live handle; `data` follows the caller's contract.
            unsafe { f(self.handle(), index, data) };
        }
    }

    fn activate(&mut self) {
        if let Some(f) = self.descriptor().activate {
            // SAFETY: live handle, every port connected (the processor connects first).
            unsafe { f(self.handle()) };
        }
    }

    fn run(&mut self, frames: u32) {
        if let Some(f) = self.descriptor().run {
            // SAFETY: live, activated handle with every port connected.
            unsafe { f(self.handle(), frames) };
        }
    }

    fn deactivate(&mut self) {
        if let Some(f) = self.descriptor().deactivate {
            // SAFETY: live handle.
            unsafe { f(self.handle()) };
        }
    }

    fn work_response(&mut self, data: &[u8]) {
        if let Some(f) = self.worker().and_then(|w| w.work_response) {
            let size = u32::try_from(data.len()).unwrap_or(0);
            // SAFETY: live handle; called from the audio callback after `run`, as the worker
            // contract asks.
            unsafe { f(self.handle(), size, data.as_ptr().cast()) };
        }
    }

    fn end_run(&mut self) {
        if let Some(f) = self.worker().and_then(|w| w.end_run) {
            // SAFETY: as in `work_response`.
            unsafe { f(self.handle()) };
        }
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.worker_thread.take() {
            let _ = thread.join();
        }
        let _calls = self.world.lock();
        // SAFETY: the worker thread is gone and the processor no longer calls the plug-in
        // (it owns this value); freed once.
        unsafe { lilv_instance_free(self.raw) };
    }
}

/// Feature records for `lilv_plugin_instantiate`: null-terminated pointer list into
/// `features`, which must outlive the call.
pub(crate) fn feature_list(features: &[Feature]) -> Vec<*const Feature> {
    features
        .iter()
        .map(core::ptr::from_ref)
        .chain(core::iter::once(core::ptr::null()))
        .collect()
}

/// Bytes of each `worker:schedule` queue direction.
const WORKER_QUEUE_BYTES: usize = 64 * 1024;
/// How long a state call waits for a running block to end.
const STATE_WAIT: Duration = Duration::from_secs(2);

/// Creates the plugin with URI `uri` of `world`: the processor over a new instance and the
/// controller beside it (parameters, state). `max_block` and `sample_rate` go into the
/// `options` feature; the processor's `prepare` sizes the buffers.
pub fn create(
    world: &Arc<LilvWorld>,
    uri: &str,
    sample_rate: f64,
    max_block: u32,
) -> Result<(Lv2Processor<LilvInstance>, Lv2Controller), PluginError> {
    let info = world
        .plugin(uri)
        .ok_or_else(|| PluginError::NotFound(uri.to_owned()))?;
    if let Some(port) = world.unusable_port(uri) {
        return Err(PluginError::Rejected(format!(
            "{uri}: port {port} is of a kind this host does not connect"
        )));
    }
    let map = process_map();
    let urid = Box::new(UridFeatures::new(Arc::clone(&map)));
    let atom_bytes = u32::try_from(ATOM_BUFFER_BYTES).unwrap_or(u32::MAX);
    let options = Box::new(OptionsFeature::new(
        &map,
        max_block,
        atom_bytes,
        sample_rate,
    ));
    let (audio_side, worker_side) = queues(WORKER_QUEUE_BYTES);
    let schedule = ScheduleFeature::new(audio_side);
    let load_default = Feature {
        uri: LOAD_DEFAULT_STATE.as_ptr(),
        data: core::ptr::null_mut(),
    };
    let features = FeatureSet::new(urid, options, &schedule, &[load_default]);
    // SAFETY: `features` (records and the data they point at) moves into the instance and
    // lives as long as it; the world is kept by the instance too.
    let raw = unsafe { world.instantiate_raw(uri, sample_rate, &features.list) };
    // SAFETY: `raw` comes from `world` with `features`; the schedule feature's audio side
    // belongs to `worker_side`.
    let core = unsafe { Core::new(raw, Arc::clone(world), features, Some(worker_side))? };
    let core = Arc::new(core);
    let plan = PortPlan::new(&info.ports);
    let controls = ControlBank::new(&plan);
    let values = Arc::clone(controls.values());
    // `state:loadDefaultState`: the state the plug-in's data gives, before the first block.
    let float = map.map_str(super::options::ATOM_FLOAT);
    for (symbol, value) in default_state(&core, &info.uri, float) {
        if let Some(i) = plan.parameters.iter().position(|p| p.symbol == symbol) {
            let port = &plan.parameters[i];
            values.set(i, value.clamp(port.min, port.max));
        }
    }
    let ids = AtomIds {
        sequence: map.map_str(ATOM_SEQUENCE),
        chunk: map.map_str(ATOM_CHUNK),
        midi: map.map_str(MIDI_EVENT),
    };
    let instance = LilvInstance {
        core: Arc::clone(&core),
    };
    let processor = Lv2Processor::new(instance, plan.clone(), controls, ids, Some(schedule));
    let ui = world.x11_ui(uri).map(|ui| {
        let symbols: Arc<[(String, u32)]> = info
            .ports
            .iter()
            .map(|p| (p.symbol.clone(), p.index))
            .collect();
        X11UiFactory::new(Arc::clone(&core), info.uri.clone(), ui, symbols)
    });
    let state = LilvState {
        core,
        gate: Arc::clone(processor.gate()),
        uri: info.uri.clone(),
        float,
    };
    let mut controller = Lv2Controller::new(descriptor(&info), &plan, values, Box::new(state));
    if let Some(ui) = ui {
        controller = controller.with_ui(Box::new(ui));
    }
    Ok((processor, controller))
}

type GetValueFn =
    unsafe extern "C" fn(*const c_char, *mut c_void, *mut u32, *mut u32) -> *const c_void;
type SetValueFn = unsafe extern "C" fn(*const c_char, *mut c_void, *const c_void, u32, u32);

#[link(name = "lilv-0")]
unsafe extern "C" {
    fn lilv_state_new_from_instance(
        plugin: *const c_void,
        instance: *mut RawInstance,
        map: *mut c_void,
        scratch_dir: *const c_char,
        copy_dir: *const c_char,
        link_dir: *const c_char,
        save_dir: *const c_char,
        get_value: GetValueFn,
        user_data: *mut c_void,
        flags: u32,
        features: *const *const Feature,
    ) -> *mut c_void;
    fn lilv_state_to_string(
        world: *mut c_void,
        map: *mut c_void,
        unmap: *mut c_void,
        state: *const c_void,
        uri: *const c_char,
        base_uri: *const c_char,
    ) -> *mut c_char;
    fn lilv_state_new_from_string(
        world: *mut c_void,
        map: *mut c_void,
        text: *const c_char,
    ) -> *mut c_void;
    fn lilv_state_restore(
        state: *const c_void,
        instance: *mut RawInstance,
        set_value: SetValueFn,
        user_data: *mut c_void,
        flags: u32,
        features: *const *const Feature,
    );
    fn lilv_state_free(state: *mut c_void);
    fn lilv_state_new_from_world(
        world: *mut c_void,
        map: *mut c_void,
        subject: *const c_void,
    ) -> *mut c_void;
    fn lilv_free(pointer: *mut c_void);
}

/// `state:loadDefaultState`: the host loads the default state the plug-in's data gives.
const LOAD_DEFAULT_STATE: &CStr = c"http://lv2plug.in/ns/ext/state#loadDefaultState";

/// Restores the default state of the plug-in `uri` (its `state:state` in the plug-in data) on
/// the new instance of `core`; returns the control port values it carries. Nothing when the
/// plug-in gives none. Runs before the processor exists, so no block can run.
fn default_state(core: &Core, uri: &str, float: u32) -> Vec<(String, f32)> {
    let world = core.world.raw_world();
    let map = core.features.urid.features()[0].data;
    let mut restored = Restored {
        float,
        values: Vec::new(),
    };
    let _calls = core.world.lock();
    let state = core
        .world
        .with_uri_node(uri, |node| {
            // SAFETY: a live world and URID map; the node lives for the call.
            unsafe { lilv_state_new_from_world(world, map, node) }
        })
        .unwrap_or(core::ptr::null_mut());
    if state.is_null() {
        return Vec::new();
    }
    // SAFETY: a live instance and a state of its world, freed here; `restored` outlives the
    // restore call; no block runs yet.
    unsafe {
        lilv_state_restore(
            state,
            core.raw,
            set_value,
            core::ptr::from_mut(&mut restored).cast(),
            0,
            core.features.list.as_ptr(),
        );
        lilv_state_free(state);
    }
    restored.values
}

/// `LV2_STATE_IS_POD | LV2_STATE_IS_PORTABLE`, as the legacy host saved.
const SAVE_FLAGS: u32 = 1 | 2;

/// Port values handed to `lilv_state_new_from_instance`: one stable slot per port.
struct PortValues<'a> {
    ports: &'a [ControlPort],
    float: u32,
    slots: Vec<f32>,
}

unsafe extern "C" fn get_value(
    symbol: *const c_char,
    user_data: *mut c_void,
    size: *mut u32,
    kind: *mut u32,
) -> *const c_void {
    // SAFETY: `user_data` is the `PortValues` of the running `save`; `symbol` is a
    // NUL-terminated port symbol; `size` and `kind` are writable (lilv's contract).
    unsafe {
        let pv = &*user_data.cast::<PortValues<'_>>();
        let symbol = CStr::from_ptr(symbol).to_string_lossy();
        let Some(i) = pv.ports.iter().position(|p| p.symbol == symbol) else {
            *size = 0;
            *kind = 0;
            return core::ptr::null();
        };
        *size = 4;
        *kind = pv.float;
        core::ptr::from_ref(&pv.slots[i]).cast()
    }
}

/// Port values `lilv_state_restore` hands back.
struct Restored {
    float: u32,
    values: Vec<(String, f32)>,
}

unsafe extern "C" fn set_value(
    symbol: *const c_char,
    user_data: *mut c_void,
    value: *const c_void,
    size: u32,
    kind: u32,
) {
    // SAFETY: `user_data` is the `Restored` of the running `load`; `value` holds `size` bytes
    // of type `kind` (lilv's contract).
    unsafe {
        let restored = &mut *user_data.cast::<Restored>();
        if kind != restored.float || size != 4 || value.is_null() || symbol.is_null() {
            return;
        }
        let symbol = CStr::from_ptr(symbol).to_string_lossy().into_owned();
        restored
            .values
            .push((symbol, value.cast::<f32>().read_unaligned()));
    }
}

/// State through `lilv`: the legacy Turtle text (`lilv_state_to_string` with URI
/// `<plugin URI>/savedState`, the subject 1.x wrote; test
/// `a_state_saved_by_1x_restores_and_ours_keeps_its_subject`); the plug-in is called only while
/// no block runs.
struct LilvState {
    core: Arc<Core>,
    gate: Arc<RunGate>,
    uri: String,
    float: u32,
}

impl LilvState {
    fn map(&self) -> *mut c_void {
        self.core.features.urid.features()[0].data
    }

    fn unmap(&self) -> *mut c_void {
        self.core.features.urid.features()[1].data
    }

    /// Waits for the plug-in's `work` to end and keeps it from starting; an error when it runs
    /// on past [`STATE_WAIT`].
    fn no_work(&self) -> Result<MutexGuard<'_, ()>, PluginError> {
        let until = Instant::now() + STATE_WAIT;
        loop {
            match self.core.working.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(TryLockError::Poisoned(e)) => return Ok(e.into_inner()),
                Err(TryLockError::WouldBlock) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(PluginError::TimedOut(
                        "the plug-in's background work did not end".to_owned(),
                    ));
                }
            }
        }
    }
}

impl StateIo for LilvState {
    fn save(
        &mut self,
        values: &ControlValues,
        ports: &[ControlPort],
    ) -> Result<Vec<u8>, PluginError> {
        let plugin = self
            .core
            .world
            .raw_plugin_ptr(&self.uri)
            .ok_or_else(|| PluginError::NotFound(self.uri.clone()))?;
        let mut pv = PortValues {
            ports,
            float: self.float,
            slots: (0..ports.len())
                .map(|i| values.get(i).unwrap_or_default())
                .collect(),
        };
        let state_uri = CString::new(format!("{}/savedState", self.uri))
            .map_err(|e| PluginError::InvalidState(e.to_string()))?;
        let (core, map, unmap) = (&self.core, self.map(), self.unmap());
        let _no_work = self.no_work()?;
        let _calls = core.world.lock();
        let text = self.gate.exclusive(STATE_WAIT, || {
            // SAFETY: a live plugin and instance of this world; no block runs (the gate); the
            // feature list and `pv` outlive the calls; the state and the text are freed here.
            unsafe {
                let state = lilv_state_new_from_instance(
                    plugin,
                    core.raw,
                    map,
                    core::ptr::null(),
                    core::ptr::null(),
                    core::ptr::null(),
                    core::ptr::null(),
                    get_value,
                    core::ptr::from_mut(&mut pv).cast(),
                    SAVE_FLAGS,
                    core.features.list.as_ptr(),
                );
                if state.is_null() {
                    return None;
                }
                let text = lilv_state_to_string(
                    core.world.raw_world(),
                    map,
                    unmap,
                    state,
                    state_uri.as_ptr(),
                    core::ptr::null(),
                );
                lilv_state_free(state);
                if text.is_null() {
                    return None;
                }
                let bytes = CStr::from_ptr(text).to_bytes().to_vec();
                lilv_free(text.cast());
                Some(bytes)
            }
        });
        match text {
            Some(Some(bytes)) => Ok(bytes),
            Some(None) => Err(PluginError::InvalidState(
                "lilv could not save the state".to_owned(),
            )),
            None => Err(PluginError::TimedOut(
                "the audio block did not end".to_owned(),
            )),
        }
    }

    fn load(&mut self, data: &[u8]) -> Result<Vec<(String, f32)>, PluginError> {
        let text = CString::new(data.split(|&b| b == 0).next().unwrap_or_default())
            .map_err(|e| PluginError::InvalidState(e.to_string()))?;
        let (core, map) = (&self.core, self.map());
        let _no_work = self.no_work()?;
        let _calls = core.world.lock();
        let mut restored = Restored {
            float: self.float,
            values: Vec::new(),
        };
        let done = self.gate.exclusive(STATE_WAIT, || {
            // SAFETY: as in `save`; `restored` outlives the call.
            unsafe {
                let state = lilv_state_new_from_string(core.world.raw_world(), map, text.as_ptr());
                if state.is_null() {
                    return false;
                }
                lilv_state_restore(
                    state,
                    core.raw,
                    set_value,
                    core::ptr::from_mut(&mut restored).cast(),
                    0,
                    core.features.list.as_ptr(),
                );
                lilv_state_free(state);
                true
            }
        });
        match done {
            Some(true) => Ok(restored.values),
            Some(false) => Err(PluginError::InvalidState("not an LV2 state".to_owned())),
            None => Err(PluginError::TimedOut(
                "the audio block did not end".to_owned(),
            )),
        }
    }
}
