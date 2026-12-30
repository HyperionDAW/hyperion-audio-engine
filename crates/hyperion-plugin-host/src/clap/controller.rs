//! The main-thread half of a CLAP instance: parameters, state and plugin-to-host events.
//!
//! * State is the raw `clap_plugin_state.save` stream, as in the legacy host. Plugins without the
//!   state extension get the legacy `HYPERION_CLAP_PARAMS` XML snapshot of their parameter
//!   values ([`crate::legacy::ClapParamSnapshot`]).
//! * Parameter values are cached here (normalized) and kept current from host edits, plugin
//!   output events and rescans. Host edits reach an active plugin through the audio half at its
//!   next block; an inactive plugin gets them through `clap_plugin_params.flush` right away (after
//!   any older edit still on its way, so the last edit always wins). A value rescan waits while
//!   host edits are in flight, so that it does not undo them in the cache.
//! * `idle` runs what the plugin asked for from its callbacks: `on_main_thread`, timers, flushes,
//!   rescans, latency and state notifications. A restart request (and an audio-port rescan) is
//!   reported as [`HostEvent::RestartRequested`]: the engine re-prepares the processor, which
//!   deactivates and re-activates the plugin.
//! * Plugin calls run inside the crash shield. Once the instance is poisoned, calls into the
//!   plugin stop: `save_state` returns the last state saved or loaded, everything else that needs
//!   the plugin fails with [`PluginError::Crashed`].

use std::cell::{Cell, OnceCell};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use clack_extensions::params::ParamRescanFlags;
use clack_extensions::timer::TimerId;
use clack_host::prelude::ClapId;
use hyperion_core::{ParamId, ParamInfo};

use super::editor::ClapEditor;
use super::events::{self, EventList, FromAudio, Output};
use super::host::lock;
use super::instance::ClapCore;
use super::params::{self, ParamList};
use super::presets::{self, Preset};
use super::processor::ParamChange;
use crate::editor_open::{OpenClock, OpenStep};
use crate::legacy::{ClapParamSnapshot, ClapPresetCache};
use crate::param_queue::ParamSender;
use crate::shield::{Fault, HOST_POISONED};
use crate::wake::{IdleWaker, PENDING_RETRY};
use crate::{
    HostEvent, ParentWindow, PluginController, PluginDescriptor, PluginEditor, PluginError,
    PluginFormatKind, PluginState,
};

/// Output events accepted from one main-thread flush.
const FLUSH_CAPACITY: usize = 512;

/// Main-thread half of a CLAP plugin instance.
pub struct ClapController {
    core: Arc<ClapCore>,
    descriptor: PluginDescriptor,
    params: ParamList,
    /// Position of each parameter id in `params.infos`.
    index: HashMap<u32, usize>,
    /// Cached normalized values, parallel to `params.infos`.
    values: Vec<f64>,
    /// Parameters the host wrote since the last value rescan: a rescan does not report them.
    host_written: HashSet<u32>,
    /// Parameters with a gesture the plugin opened and has not ended.
    open_gestures: Vec<u32>,
    to_processor: ParamSender<ParamChange>,
    /// Raised when a host edit is queued for the active processor
    /// ([`PluginController::host_edit_wake`]); the engine's idle gate clears it.
    host_edit_wake: Arc<std::sync::atomic::AtomicBool>,
    from_processor: hyperion_rt::spsc::Consumer<FromAudio>,
    handler: Option<Box<dyn FnMut(HostEvent)>>,
    /// The last editor open's report ([`PluginController::last_editor_open`]).
    last_open: Option<crate::EditorOpenReport>,
    /// Every delivered event folded into notices, whichever handler is installed.
    notices: crate::ParamNotices,
    /// Last state blob saved or loaded (returned by `save_state` once the plugin crashed).
    last_state: Option<Vec<u8>>,
    /// Scratch list of due timer ids.
    due: Vec<u32>,
    /// When `idle` last ran (base of the pending-work retry deadline).
    last_idle: Instant,
    /// [`HostEvent::Crashed`] went out for the fault that poisoned the instance.
    crash_reported: bool,
    /// Presets found by preset discovery (first asked for by `programs`).
    presets: OnceCell<Arc<Vec<Preset>>>,
    /// A discovery was requested; its completion raises `HostEvent::ProgramsChanged`.
    preset_wait: Cell<bool>,
    /// Where discovered preset lists are remembered.
    preset_cache: Option<ClapPresetCache>,
    /// Index into `presets` of the preset loaded last.
    current_preset: Option<usize>,
}

impl core::fmt::Debug for ClapController {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ClapController")
            .field("descriptor", &self.descriptor)
            .field("params", &self.params.infos.len())
            .finish_non_exhaustive()
    }
}

impl ClapController {
    pub(crate) fn new(
        core: Arc<ClapCore>,
        descriptor: PluginDescriptor,
        to_processor: hyperion_rt::spsc::Producer<ParamChange>,
        from_processor: hyperion_rt::spsc::Consumer<FromAudio>,
    ) -> Self {
        let mut controller = Self {
            core,
            descriptor,
            params: ParamList::default(),
            index: HashMap::new(),
            values: Vec::new(),
            host_written: HashSet::new(),
            open_gestures: Vec::new(),
            to_processor: ParamSender::new(to_processor),
            host_edit_wake: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            from_processor,
            handler: None,
            last_open: None,
            notices: crate::ParamNotices::default(),
            last_state: None,
            due: Vec::new(),
            last_idle: Instant::now(),
            crash_reported: false,
            presets: OnceCell::new(),
            preset_wait: Cell::new(false),
            preset_cache: None,
            current_preset: None,
        };
        controller.rescan_params();
        controller
    }

    /// Sets where preset lists are remembered and asks for the list, so a discovery that is
    /// needed runs in the background while the instance is being set up.
    pub(crate) fn with_preset_cache(mut self, cache: Option<ClapPresetCache>) -> Self {
        self.preset_cache = cache;
        let _ = self.presets();
        self
    }

    /// Marks a risky call into this plug-in until the guard drops ([`crate::crash_marker`]).
    fn inside(&self) -> crate::crash_marker::Inside {
        crate::crash_marker::inside(
            self.descriptor.format,
            &self.descriptor.path,
            &self.descriptor.name,
        )
    }

    fn crashed(&self) -> PluginError {
        PluginError::Crashed(
            self.core
                .fault()
                .map_or_else(|| "plugin fault".to_owned(), |f| f.to_string()),
        )
    }

    /// The fault that disabled the plugin, if it crashed.
    pub fn fault(&self) -> Option<crate::shield::Fault> {
        self.core.fault()
    }

    /// Module the plugin was loaded from.
    pub fn module_path(&self) -> &std::path::Path {
        self.core.path()
    }

    /// CLAP plugin id.
    pub fn plugin_id(&self) -> &str {
        self.core.plugin_id()
    }

    /// `true` when the plugin implements `clap_plugin_state` (otherwise the legacy parameter
    /// snapshot is saved).
    pub fn has_state_extension(&self) -> bool {
        self.core.ext.state.is_some()
    }

    /// The plugin's presets: empty without `clap_plugin_preset_load` (then the host offers only
    /// state save and load). Empty until the list is known: discovery never runs on this thread
    /// ([`presets::request`]); `HostEvent::ProgramsChanged` follows when a queued one is done.
    /// The list of a controller is fixed once it has one, so program indices stay valid.
    fn presets(&self) -> &[Preset] {
        if let Some(list) = self.presets.get() {
            return list;
        }
        if self.core.ext.preset_load.is_none() || !self.core.on_main_thread() {
            return &[];
        }
        let notify = (!self.preset_wait.replace(true)).then(|| {
            let requests = Arc::clone(&self.core.requests);
            Box::new(move || requests.push_event(HostEvent::ProgramsChanged)) as presets::Notify
        });
        let Some(list) = presets::request(
            self.core.entry(),
            &self.descriptor.path,
            self.core.plugin_id(),
            self.preset_cache.as_ref(),
            notify,
        ) else {
            return &[];
        };
        self.presets.get_or_init(|| list)
    }

    /// Raises [`HostEvent::Crashed`] once after a fault poisoned the instance. The fault itself
    /// may happen on the audio thread, which only sets the core's atomic flag; the event is
    /// raised here, on the plugin main thread, from `idle`.
    fn report_crash(&mut self) {
        if self.core.is_poisoned() && !self.crash_reported {
            self.crash_reported = true;
            // In process: the recovery path reopens the plug-in (sandboxed) with its last state.
            self.emit(HostEvent::Crashed { restartable: true });
        }
    }

    fn emit(&mut self, event: HostEvent) {
        self.notices.observe(&event);
        if let Some(handler) = self.handler.as_mut() {
            handler(event);
        }
    }

    /// `clap_plugin_preset_load::from_location` on the plugin main thread, with the plugin's
    /// `on_error` text in the error.
    fn load_location(
        &mut self,
        location: &presets::PresetLocation,
        load_key: Option<&std::ffi::CStr>,
        name: &str,
    ) -> Result<(), PluginError> {
        let ext = self.core.ext.preset_load.ok_or(PluginError::Unsupported)?;
        lock(&self.core.requests.preset_error).take();
        let loaded = self
            .core
            .main(|i| ext.load_from_location(&i.plugin_handle(), location.as_location(), load_key))
            .ok_or_else(|| self.crashed())?;
        if loaded.is_err() {
            let why = lock(&self.core.requests.preset_error)
                .take()
                .unwrap_or_else(|| "the plugin refused it".to_owned());
            return Err(PluginError::Rejected(format!(
                "preset {name:?} did not load: {why}"
            )));
        }
        Ok(())
    }

    /// Re-reads the parameter list and values.
    fn rescan_params(&mut self) {
        let Some(ext) = self.core.ext.params else {
            return;
        };
        let Some(list) = self.core.main(|i| params::read(&ext, &i.plugin_handle())) else {
            return;
        };
        self.index = list
            .infos
            .iter()
            .enumerate()
            .map(|(i, p)| (p.id.0, i))
            .collect();
        self.core.set_param_table(list.table.clone());
        self.values = list.infos.iter().map(|p| p.default_normalized).collect();
        self.params = list;
        self.refresh_values(false);
    }

    /// Re-reads every value from the plugin; with `notify`, reports the ones that changed.
    fn refresh_values(&mut self, notify: bool) {
        let Some(ext) = self.core.ext.params else {
            return;
        };
        let table = &self.params.table;
        let ids: Vec<u32> = self.params.infos.iter().map(|p| p.id.0).collect();
        let Some(read) = self.core.main(|i| {
            let handle = i.plugin_handle();
            ids.iter()
                .map(|&id| {
                    // One that is no number keeps the last known value.
                    let plain = ClapId::from_raw(id)
                        .and_then(|cid| ext.get_value(&handle, cid))
                        .filter(|plain| plain.is_finite())?;
                    Some(table.find(id)?.to_normalized(plain))
                })
                .collect::<Vec<Option<f64>>>()
        }) else {
            return;
        };
        let mut changed = Vec::new();
        for ((value, read), id) in self.values.iter_mut().zip(read).zip(&ids) {
            if let Some(v) = read
                && (*value - v).abs() > f64::EPSILON
            {
                *value = v;
                // What the host wrote (perhaps quantised by the plugin) is not the plugin's change.
                if !self.host_written.contains(id) {
                    changed.push((*id, v));
                }
            }
        }
        self.host_written.clear();
        if notify {
            for (id, v) in changed {
                self.emit(HostEvent::ParamChanged(ParamId(id), v));
            }
        }
    }

    /// Applies a plugin-side change to the cache and reports it.
    fn apply_output(&mut self, output: Output) {
        match output {
            Output::Param { id, normalized, .. } => {
                if let Some(&i) = self.index.get(&id) {
                    self.values[i] = normalized;
                }
                self.emit(HostEvent::ParamChanged(ParamId(id), normalized));
            }
            Output::Gesture { id, begin } => {
                if begin {
                    if !self.open_gestures.contains(&id) {
                        self.open_gestures.push(id);
                    }
                } else {
                    self.open_gestures.retain(|g| *g != id);
                }
                self.emit(if begin {
                    HostEvent::GestureBegin(ParamId(id))
                } else {
                    HostEvent::GestureEnd(ParamId(id))
                });
            }
            Output::Event(_) => {}
        }
    }

    /// `clap_plugin_params.flush` on the main thread (inactive plugins only).
    /// Flushes `input` (host edits of the parameters `written`) and applies the plugin's answers.
    fn flush(&mut self, input: &EventList, written: &[u32]) {
        let mut out = EventList::with_capacity(FLUSH_CAPACITY);
        self.core.flush_params(input, &mut out);
        let table = self.params.table.clone();
        let outputs: Vec<Output> = out
            .iter()
            .filter_map(|h| events::map_output(h, 1, &table))
            .collect();
        for output in outputs {
            match output {
                Output::Param { id, normalized, .. } if written.contains(&id) => {
                    self.apply_echo(id, normalized);
                }
                other => self.apply_output(other),
            }
        }
    }

    /// The plugin reported a value of a parameter the host just wrote: the cache follows, and
    /// only a change inside a gesture of the plugin is reported (the user moved it).
    fn apply_echo(&mut self, id: u32, normalized: f64) {
        if self.open_gestures.contains(&id) {
            self.apply_output(Output::Param {
                frame: 0,
                id,
                normalized,
            });
        } else if let Some(&i) = self.index.get(&id) {
            self.values[i] = normalized;
        }
    }

    /// While the plugin is inactive, edits still waiting for room in the audio queue go straight
    /// to the plugin: they are older than any edit made from now on.
    fn deliver_waiting(&mut self) {
        if self.core.active.load(Ordering::Acquire) {
            return;
        }
        let waiting = self.to_processor.take_waiting();
        if waiting.is_empty() {
            return;
        }
        let mut input = EventList::with_capacity(waiting.len());
        let mut written = Vec::with_capacity(waiting.len());
        for change in waiting {
            if let Some(slot) = self.params.table.find(change.id) {
                let plain = slot.to_plain(change.value);
                input.push(&events::param_value(0, slot.id, slot.cookie, plain));
                written.push(change.id);
            }
        }
        self.flush(&input, &written);
    }

    /// Host edits sent to the active plugin that it has not received yet.
    fn edits_in_flight(&self) -> bool {
        self.core.active.load(Ordering::Acquire)
            && (self.to_processor.waiting() > 0
                || self.to_processor.pushed() != self.core.delivered.load(Ordering::Acquire))
    }

    /// Runs due plugin timers.
    fn run_timers(&mut self) {
        let Some(timer) = self.core.ext.timer else {
            return;
        };
        self.core.requests.due_timers(Instant::now(), &mut self.due);
        for &id in &self.due {
            self.core
                .main(|i| timer.on_timer(&i.plugin_handle(), TimerId(id)));
        }
    }

    /// Calls `on_fd` for every registered file descriptor that is ready (`posix-fd-support`).
    #[cfg(target_os = "linux")]
    fn run_fds(&mut self) {
        use clack_extensions::posix_fd::FdFlags;

        let Some(posix_fd) = self.core.ext.posix_fd else {
            return;
        };
        let table = lock(&self.core.requests.fds).clone();
        if table.is_empty() {
            return;
        }
        let mut ready = Vec::new();
        super::posix_fd::ready(&table, &mut ready);
        for (fd, flags) in ready {
            // The plugin may unregister descriptors from inside `on_fd`.
            if !lock(&self.core.requests.fds)
                .entries()
                .iter()
                .any(|&(f, _)| f == fd)
            {
                continue;
            }
            self.core.main(|i| {
                posix_fd.on_fd(&i.plugin_handle(), fd, FdFlags::from_bits_truncate(flags));
            });
        }
    }

    fn info(&self, id: ParamId) -> Option<&ParamInfo> {
        self.index
            .get(&id.0)
            .and_then(|&i| self.params.infos.get(i))
    }
}

impl PluginController for ClapController {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn params(&self) -> &[ParamInfo] {
        &self.params.infos
    }

    fn mpe_profile(&self) -> crate::mpe::MpeProfile {
        let notes = self.core.notes;
        if notes.ports == 0 {
            crate::mpe::MpeProfile::no_midi()
        } else if notes.midi() {
            let mut profile = crate::mpe::MpeProfile::raw_midi(&self.params.infos);
            // The note port prefers CLAP note events: per-note pitch goes as tuning expressions.
            profile.native_tuning = notes.clap_notes;
            profile
        } else {
            crate::mpe::MpeProfile::clap_notes_only(&self.params.infos)
        }
    }

    fn param_value(&self, id: ParamId) -> f64 {
        self.index
            .get(&id.0)
            .and_then(|&i| self.values.get(i))
            .copied()
            .unwrap_or(0.0)
    }

    fn format_param(&self, id: ParamId, normalized: f64) -> String {
        let Some(slot) = self.params.table.find(id.0) else {
            return format!("{normalized:.3}");
        };
        let plain = slot.to_plain(normalized);
        if let (Some(ext), Some(cid)) = (self.core.ext.params, ClapId::from_raw(id.0)) {
            let text = self.core.main(|i| {
                let mut buffer = [0u8; 256];
                ext.value_to_text(&i.plugin_handle(), cid, plain, &mut buffer)
                    .ok()
                    .map(|t| String::from_utf8_lossy(t).into_owned())
            });
            if let Some(Some(text)) = text {
                return text;
            }
        }
        // Legacy fallback: integers for stepped parameters, three decimals otherwise.
        if slot.stepped {
            format!("{plain:.0}")
        } else {
            format!("{plain:.3}")
        }
    }

    fn parse_param(&self, id: ParamId, text: &str) -> Option<f64> {
        let slot = self.params.table.find(id.0)?;
        let ext = self.core.ext.params?;
        let cid = ClapId::from_raw(id.0)?;
        let text = std::ffi::CString::new(text.trim()).ok()?;
        let plain = self
            .core
            .main(|i| ext.text_to_value(&i.plugin_handle(), cid, &text))
            .flatten()?;
        plain.is_finite().then(|| slot.to_normalized(plain))
    }

    fn save_state(&mut self) -> Result<PluginState, PluginError> {
        self.core.check_main_thread("save_state");
        if !self.core.is_poisoned() {
            self.deliver_waiting();
            let data = if let Some(state) = self.core.ext.state {
                let mut bytes = Vec::new();
                let saved = self
                    .core
                    .main(|i| state.save(&i.plugin_handle(), &mut bytes).is_ok());
                match saved {
                    Some(true) => Some(bytes),
                    Some(false) => {
                        return Err(PluginError::InvalidState(
                            "the plugin could not save its state".into(),
                        ));
                    }
                    None => None,
                }
            } else {
                // Plain values as the plugin reports them (the cache only where it cannot).
                let ext = self.core.ext.params;
                let table = &self.params.table;
                let cached: Vec<(u32, f64)> = self
                    .params
                    .infos
                    .iter()
                    .zip(&self.values)
                    .filter_map(|(info, &n)| Some((info.id.0, table.find(info.id.0)?.to_plain(n))))
                    .collect();
                let values = self
                    .core
                    .main(|i| {
                        let handle = i.plugin_handle();
                        cached
                            .iter()
                            .map(|&(id, fallback)| {
                                let read = ext.and_then(|ext| {
                                    ClapId::from_raw(id).and_then(|c| ext.get_value(&handle, c))
                                });
                                (id, read.filter(|v| v.is_finite()).unwrap_or(fallback))
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_else(|| cached.clone());
                Some(ClapParamSnapshot { values }.encode())
            };
            if let Some(data) = data
                && !self.core.is_poisoned()
            {
                self.last_state = Some(data);
            }
        }
        // A crashed plugin keeps its last known state (legacy behaviour).
        let data = self.last_state.clone().ok_or_else(|| self.crashed())?;
        Ok(PluginState {
            format: PluginFormatKind::Clap,
            data,
        })
    }

    fn load_state(&mut self, state: &PluginState) -> Result<(), PluginError> {
        self.core.check_main_thread("load_state");
        if state.format != PluginFormatKind::Clap {
            return Err(PluginError::InvalidState(format!(
                "{:?} state given to a CLAP plugin",
                state.format
            )));
        }
        if self.core.is_poisoned() {
            return Err(self.crashed());
        }
        let _inside = self.inside();
        self.notices.mark_state_touched();
        if let Some(ext) = self.core.ext.state {
            let mut reader: &[u8] = &state.data;
            let loaded = self
                .core
                .main(|i| ext.load(&i.plugin_handle(), &mut reader).is_ok());
            match loaded {
                Some(true) => {}
                Some(false) => {
                    return Err(PluginError::InvalidState(
                        "the plugin rejected the state".into(),
                    ));
                }
                None => return Err(self.crashed()),
            }
            self.refresh_values(true);
        } else {
            let snapshot = ClapParamSnapshot::decode(&state.data).ok_or_else(|| {
                PluginError::InvalidState("not a HYPERION_CLAP_PARAMS snapshot".into())
            })?;
            for (id, plain) in snapshot.values {
                let Some(slot) = self.params.table.find(id).copied() else {
                    continue;
                };
                self.set_param_value(ParamId(id), slot.to_normalized(plain))?;
            }
        }
        if self.core.is_poisoned() {
            return Err(self.crashed());
        }
        self.core.refresh_latency();
        self.last_state = Some(state.data.clone());
        Ok(())
    }

    fn has_editor(&self) -> bool {
        self.descriptor.has_editor
    }

    fn open_editor(&mut self, parent: ParentWindow) -> Result<Box<dyn PluginEditor>, PluginError> {
        self.core.check_main_thread("open_editor");
        if self.core.is_poisoned() {
            return Err(self.crashed());
        }
        self.open_editor_scaled(parent, 1.0)
    }

    fn open_editor_scaled(
        &mut self,
        parent: ParentWindow,
        scale: f64,
    ) -> Result<Box<dyn PluginEditor>, PluginError> {
        self.core.check_main_thread("open_editor");
        if self.core.is_poisoned() {
            return Err(self.crashed());
        }
        let _inside = self.inside();
        // What the user does in the editor may not all reach the event stream.
        self.notices.mark_state_touched();
        let mut clock = OpenClock::start();
        let opened = ClapEditor::open(Arc::clone(&self.core), parent, scale, &mut clock);
        let opened = opened.map(|editor| {
            clock.enter(OpenStep::FirstSize);
            let size = editor.size();
            (editor, size)
        });
        let mut report = clock.finish(opened.as_ref().map(|(_, size)| *size));
        report.visible_child = crate::editor_open::visible_child(parent);
        self.last_open = Some(report);
        let (editor, _) = opened?;
        Ok(Box::new(editor))
    }

    fn last_editor_open(&self) -> Option<crate::EditorOpenReport> {
        self.last_open.clone()
    }

    fn set_host_event_handler(&mut self, handler: Box<dyn FnMut(HostEvent)>) {
        self.handler = Some(handler);
    }

    fn drain_param_notices(&mut self, f: &mut dyn FnMut(crate::ParamNotice)) {
        self.notices.drain(f);
    }

    fn take_restart_request(&mut self) -> bool {
        self.notices.take_restart_request()
    }

    fn take_params_changed(&mut self) -> bool {
        self.notices.take_params_changed()
    }

    fn take_state_touched(&mut self) -> bool {
        // A "state dirty" the plug-in raised that no idle delivered yet counts too.
        let waiting = self.core.requests.state_dirty.load(Ordering::Acquire);
        self.notices.take_state_touched() || waiting
    }

    fn idle(&mut self) {
        let loaded = lock(&self.core.requests.preset_loaded).take();
        if let Some((location, key)) = loaded {
            self.current_preset = self
                .presets()
                .iter()
                .position(|p| p.is(&location, key.as_deref()));
        }
        self.core.check_main_thread("idle");
        self.last_idle = Instant::now();
        while let Some(message) = self.from_processor.pop() {
            match message {
                FromAudio::Value(id, value) => self.apply_output(Output::Param {
                    frame: 0,
                    id: id.0,
                    normalized: value,
                }),
                FromAudio::Automated(id, value) => {
                    if let Some(&i) = self.index.get(&id.0) {
                        self.values[i] = value;
                    }
                    self.host_written.insert(id.0);
                }
                FromAudio::Echo(id, value) => self.apply_echo(id.0, value),
                FromAudio::GestureBegin(id) => self.apply_output(Output::Gesture {
                    id: id.0,
                    begin: true,
                }),
                FromAudio::GestureEnd(id) => self.apply_output(Output::Gesture {
                    id: id.0,
                    begin: false,
                }),
            }
        }
        if self.core.notices_lost.swap(false, Ordering::AcqRel) {
            if self.edits_in_flight() {
                // Reading now would undo host edits in the cache; try again on a later idle.
                self.core.notices_lost.store(true, Ordering::Release);
            } else {
                self.refresh_values(false);
                self.emit(HostEvent::ParamValuesChanged);
            }
        }
        if self.core.is_poisoned() {
            self.report_crash();
            return;
        }
        if self.core.active.load(Ordering::Acquire) {
            self.to_processor.flush();
        } else {
            self.deliver_waiting();
        }
        let requests = Arc::clone(&self.core.requests);
        if requests.callback.swap(false, Ordering::AcqRel) {
            self.core.main(|i| i.call_on_main_thread_callback());
        }
        self.run_timers();
        #[cfg(target_os = "linux")]
        self.run_fds();
        if requests.flush.swap(false, Ordering::AcqRel) {
            self.flush(&EventList::with_capacity(1), &[]);
        }
        let rescan =
            ParamRescanFlags::from_bits_truncate(requests.param_rescan.swap(0, Ordering::AcqRel));
        if rescan.intersects(ParamRescanFlags::ALL | ParamRescanFlags::INFO) {
            self.rescan_params();
            self.emit(HostEvent::ParamsChanged);
        } else if rescan.contains(ParamRescanFlags::VALUES) {
            if self.edits_in_flight() {
                // The plugin has not seen every host edit yet; reading its values now would undo
                // them in the cache. Retry on a later idle.
                requests
                    .param_rescan
                    .fetch_or(ParamRescanFlags::VALUES.bits(), Ordering::AcqRel);
            } else {
                self.refresh_values(true);
            }
        }
        let restart = requests.restart.swap(false, Ordering::AcqRel);
        let ports = requests.audio_ports_changed.swap(false, Ordering::AcqRel);
        if restart || ports {
            self.emit(HostEvent::RestartRequested);
        }
        if requests.latency_changed.swap(false, Ordering::AcqRel) {
            self.core.refresh_latency();
        }
        if requests.latency_moved.swap(false, Ordering::AcqRel) {
            self.emit(HostEvent::LatencyChanged);
        }
        if requests.state_dirty.swap(false, Ordering::AcqRel) {
            self.emit(HostEvent::StateDirty);
        }
        while let Some(event) = requests.pop_event() {
            self.emit(event);
        }
        // A main-thread call above may have faulted.
        self.report_crash();
    }

    fn set_param_value(&mut self, id: ParamId, normalized: f64) -> Result<(), PluginError> {
        self.core.check_main_thread("set_param_value");
        if self.core.is_poisoned() {
            return Err(self.crashed());
        }
        let Some(slot) = self.params.table.find(id.0).copied() else {
            return Err(PluginError::NotFound(format!("parameter {}", id.0)));
        };
        let normalized = normalized.clamp(0.0, 1.0);
        if let Some(&i) = self.index.get(&id.0) {
            self.values[i] = normalized;
        }
        self.host_written.insert(id.0);
        self.notices.mark_state_touched();
        if self.core.active.load(Ordering::Acquire) {
            self.to_processor.send(ParamChange {
                id: id.0,
                value: normalized,
            });
            // Only a processed block hands it to the plug-in: a resting engine runs one.
            self.host_edit_wake.store(true, Ordering::Relaxed);
        } else {
            self.deliver_waiting();
            let mut input = EventList::with_capacity(1);
            input.push(&events::param_value(
                0,
                slot.id,
                slot.cookie,
                slot.to_plain(normalized),
            ));
            self.flush(&input, &[id.0]);
            if self.core.is_poisoned() {
                return Err(self.crashed());
            }
        }
        Ok(())
    }

    fn programs(&self) -> Vec<String> {
        self.presets().iter().map(|p| p.name.clone()).collect()
    }

    fn current_program(&self) -> Option<usize> {
        self.current_preset
    }

    /// Loads preset `index` through `clap_plugin_preset_load` and returns the state after it.
    fn set_program(&mut self, index: usize) -> Result<PluginState, PluginError> {
        if self.core.ext.preset_load.is_none() {
            return Err(PluginError::Unsupported);
        }
        let preset = self
            .presets()
            .get(index)
            .cloned()
            .ok_or_else(|| PluginError::Rejected(format!("no program {index}")))?;
        self.notices.mark_state_touched();
        self.load_location(&preset.location, preset.load_key.as_deref(), &preset.name)?;
        self.current_preset = Some(index);
        self.save_state()
    }

    /// Loads the file through `clap_plugin_preset_load` (location kind `FILE`, no load key).
    fn load_preset_file(&mut self, path: &std::path::Path) -> Result<PluginState, PluginError> {
        let text = path
            .to_str()
            .and_then(|p| std::ffi::CString::new(p).ok())
            .ok_or_else(|| PluginError::Rejected("preset path is not UTF-8".to_owned()))?;
        let name = path.display().to_string();
        self.notices.mark_state_touched();
        self.load_location(&presets::PresetLocation::File(text), None, &name)?;
        self.current_preset = None;
        self.save_state()
    }

    fn set_bypassed(&mut self, bypassed: bool) -> Result<(), PluginError> {
        let id = self.params.bypass.ok_or(PluginError::Unsupported)?;
        self.set_param_value(ParamId(id), if bypassed { 1.0 } else { 0.0 })
    }

    fn latency_frames(&self) -> u32 {
        self.core.latency.load(Ordering::Acquire)
    }

    fn request_reset(&mut self) {
        self.core.reset_requested.store(true, Ordering::Release);
    }

    fn dropped_event_count(&self) -> u64 {
        self.core.dropped_events.load(Ordering::Relaxed)
    }

    fn start_refused_count(&self) -> u64 {
        self.core.start_refused.load(Ordering::Relaxed)
    }

    fn process_error_count(&self) -> u64 {
        self.core.process_errors.load(Ordering::Relaxed)
    }

    fn is_crashed(&self) -> bool {
        self.core.is_poisoned()
    }

    fn next_idle_deadline(&self) -> Option<Instant> {
        if self.core.is_poisoned() {
            // The crash is reported by the next idle.
            return (!self.crash_reported).then_some(self.last_idle);
        }
        let requests = &self.core.requests;
        let pending = (requests.pending() || self.to_processor.waiting() > 0)
            .then(|| self.last_idle + PENDING_RETRY);
        let timer = self.core.ext.timer.and_then(|_| requests.next_timer_due());
        #[cfg(target_os = "linux")]
        let timer = {
            let poll = (!lock(&requests.fds).is_empty())
                .then(|| self.last_idle + super::posix_fd::POLL_INTERVAL);
            timer.into_iter().chain(poll).min()
        };
        pending.into_iter().chain(timer).min()
    }

    fn set_idle_waker(&mut self, waker: IdleWaker) {
        self.core.requests.waker.set(waker);
    }

    fn has_midi_output(&self) -> bool {
        self.core.note_outputs > 0
    }

    fn editor_wake(&self) -> Option<Arc<std::sync::atomic::AtomicBool>> {
        Some(Arc::clone(&self.core.requests.process_wanted))
    }

    fn host_edit_wake(&self) -> Option<Arc<std::sync::atomic::AtomicBool>> {
        Some(Arc::clone(&self.host_edit_wake))
    }

    fn host_edits_in_flight(&mut self) -> bool {
        self.core.check_main_thread("host_edits_in_flight");
        if self.core.is_poisoned() {
            return false;
        }
        if self.core.active.load(Ordering::Acquire) {
            self.to_processor.flush();
        } else {
            self.deliver_waiting();
        }
        let in_flight = self.edits_in_flight();
        if in_flight {
            self.host_edit_wake.store(true, Ordering::Relaxed);
        }
        in_flight
    }

    fn accepts_midi(&self) -> bool {
        self.core.notes.ports > 0
    }

    fn poison(&mut self) {
        self.core.poison(Fault {
            code: HOST_POISONED,
        });
    }

    fn run_shielded(&mut self, call: &mut dyn FnMut()) -> Result<(), PluginError> {
        self.core.check_main_thread("run_shielded");
        self.core.guarded(call).ok_or_else(|| self.crashed())
    }
}

impl ClapController {
    /// Metadata of parameter `id`.
    pub fn param_info(&self, id: ParamId) -> Option<&ParamInfo> {
        self.info(id)
    }
}
