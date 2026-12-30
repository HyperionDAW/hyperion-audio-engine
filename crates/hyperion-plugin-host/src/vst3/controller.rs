//! The main-thread half of a VST3 instance: parameters, state and plugin-to-host events.
//!
//! State uses the legacy container (`VC2!` binary XML `VST3PluginState` with base64 `IComponent`
//! and `IEditController` children), so blobs saved by HyperION 1.x load unchanged and
//! new saves are readable by it.
//!
//! Plugin calls run inside the crash shield. Once the instance is poisoned, calls into the plugin
//! stop: `save_state` returns the last state saved or loaded, everything else that needs the
//! plugin fails with [`PluginError::Crashed`].

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::ThreadId;
use std::time::Instant;

use hyperion_core::{ParamFlags, ParamId, ParamInfo, ParamRange};
use vst3::ComPtr;
use vst3::Steinberg::Vst::{
    IComponentTrait, IEditController, IEditControllerTrait, IUnitInfo, IUnitInfoTrait, ParamID,
    ParameterInfo, ParameterInfo_::ParameterFlags_, ProgramListID, ProgramListInfo, RestartFlags_,
    String128, UnitID, UnitInfo, kNoProgramListId, kRootUnitId,
};

use super::editor::Vst3Editor;
use super::host::{EditShared, FromProcessor, ParamChange, lock};
use super::instance::Vst3Core;
use super::stream::MemoryStream;
use super::util::{copy_to_tchar, ok, tchar_to_string};
use crate::editor_open::{OpenClock, OpenStep};
use crate::legacy::Vst3StateBlob;
use crate::reported::{self, normalized, reserve_for};
use crate::shield::{Fault, HOST_POISONED};
use crate::wake::{IdleWaker, PENDING_RETRY};
use crate::{
    HostEvent, ParentWindow, PluginController, PluginDescriptor, PluginEditor, PluginError,
    PluginFormatKind, PluginState,
};

/// Main-thread half of a VST3 plugin instance.
pub struct Vst3Controller {
    core: Arc<Vst3Core>,
    descriptor: PluginDescriptor,
    params: Vec<ParamInfo>,
    /// Position of each parameter id in `params`.
    index: std::collections::HashMap<ParamID, usize>,
    /// Last value of each parameter the host was told about (or set itself), in `params` order:
    /// what `restartComponent(kParamValuesChanged)` is compared with.
    values: Vec<f64>,
    /// Parameters the host wrote since the last `kParamValuesChanged` read: that read does not
    /// report them.
    host_written: std::collections::HashSet<ParamID>,
    bypass: Option<ParamID>,
    program: Option<ProgramParam>,
    /// Output buses left inactive by the negotiation.
    pub(crate) disabled_outputs: usize,
    /// Every output bus the component declares ([`PluginController::output_buses`]).
    pub(crate) declared_outputs: Vec<hyperion_core::BusInfo>,
    /// Event (MIDI) input buses of the component.
    pub(crate) event_inputs: usize,
    /// Event (MIDI) output buses of the component.
    pub(crate) event_outputs: usize,
    shared: Arc<EditShared>,
    from_processor: hyperion_rt::spsc::Consumer<FromProcessor>,
    handler: Option<Box<dyn FnMut(HostEvent)>>,
    /// The last editor open's report ([`PluginController::last_editor_open`]).
    last_open: Option<crate::EditorOpenReport>,
    /// Every delivered event folded into notices, whichever handler is installed.
    notices: crate::ParamNotices,
    owner: ThreadId,
    /// Last state blob saved or loaded (returned by `save_state` once the plugin crashed).
    last_state: Option<Vec<u8>>,
    /// When `idle` last ran (base of the pending-work retry deadline).
    last_idle: Instant,
    /// [`HostEvent::Crashed`] went out for the fault that poisoned the instance.
    crash_reported: bool,
}

impl core::fmt::Debug for Vst3Controller {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Vst3Controller")
            .field("descriptor", &self.descriptor)
            .field("params", &self.params.len())
            .finish_non_exhaustive()
    }
}

/// The program-change parameter (`kIsProgramChange`) that selects programs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProgramParam {
    id: ParamID,
    /// Unit the parameter belongs to; its program list names the programs.
    unit: UnitID,
    /// Step count: programs - 1.
    steps: i32,
}

/// What [`read_params`] finds.
#[derive(Default)]
pub(crate) struct ParamList {
    params: Vec<ParamInfo>,
    bypass: Option<ParamID>,
    program: Option<ProgramParam>,
}

/// Reads the parameter list of `controller` with the bypass and program-change parameters (the
/// root unit's program parameter wins over one of a sub-unit).
pub(crate) fn read_params(controller: Option<&ComPtr<IEditController>>) -> ParamList {
    let mut list = ParamList {
        params: Vec::new(),
        bypass: None,
        program: None,
    };
    let Some(controller) = controller else {
        return list;
    };
    // SAFETY: plain query.
    let reported = unsafe { controller.getParameterCount() };
    let count = reported::count(reported, reported::MAX_PARAMS);
    list.params
        .reserve(reserve_for(u32::try_from(count).unwrap_or(0)));
    for index in 0..count {
        // SAFETY: plain data; zero is valid.
        let mut info: ParameterInfo = unsafe { core::mem::zeroed() };
        // SAFETY: valid out-pointer.
        if !ok(unsafe { controller.getParameterInfo(index, &raw mut info) }) {
            continue;
        }
        let has = |flag: i32| info.flags & flag != 0;
        let mut flags = ParamFlags::NONE;
        if has(ParameterFlags_::kCanAutomate) {
            flags |= ParamFlags::AUTOMATABLE;
        }
        if has(ParameterFlags_::kIsReadOnly) {
            flags |= ParamFlags::READ_ONLY;
        }
        if has(ParameterFlags_::kIsHidden) {
            flags |= ParamFlags::HIDDEN;
        }
        // Some plug-ins set the list flag on continuous parameters (no steps): a list needs steps.
        if has(ParameterFlags_::kIsList) && info.stepCount > 0 {
            flags |= ParamFlags::LIST;
        }
        if has(ParameterFlags_::kIsProgramChange) {
            flags |= ParamFlags::PROGRAM_CHANGE;
            let candidate = ProgramParam {
                id: info.id,
                unit: info.unitId,
                steps: info.stepCount,
            };
            match list.program {
                Some(p) if p.unit == kRootUnitId || info.unitId != kRootUnitId => {}
                _ if info.stepCount > 0 => list.program = Some(candidate),
                _ => {}
            }
        }
        if has(ParameterFlags_::kIsBypass) {
            flags |= ParamFlags::BYPASS;
            list.bypass.get_or_insert(info.id);
        }
        let range = if info.stepCount > 0 {
            ParamRange::Stepped {
                min: 0,
                max: info.stepCount,
            }
        } else {
            ParamRange::Linear { min: 0.0, max: 1.0 }
        };
        list.params.push(ParamInfo {
            id: ParamId(info.id),
            name: tchar_to_string(&info.title),
            short_name: tchar_to_string(&info.shortTitle),
            unit: tchar_to_string(&info.units),
            group: String::new(),
            range,
            default_normalized: normalized(info.defaultNormalizedValue).unwrap_or(0.0),
            flags,
        });
    }
    list
}

/// The program list a unit declares (`UnitInfo::programListId`), when it declares one.
///
/// # Safety
/// Plugin main thread; `info` belongs to a live controller.
unsafe fn program_list_of(info: &ComPtr<IUnitInfo>, unit: UnitID) -> Option<ProgramListID> {
    // SAFETY: as the caller promises.
    let count = reported::count(unsafe { info.getUnitCount() }, reported::MAX_UNITS);
    // SAFETY: as the caller promises; each query writes into a zeroed local.
    let units = (0..count).filter_map(|index| unsafe {
        let mut entry: UnitInfo = core::mem::zeroed();
        ok(info.getUnitInfo(index, &raw mut entry)).then_some(entry)
    });
    units
        .map(|entry| (entry.id, entry.programListId))
        .find(|(id, _)| *id == unit)
        .map(|(_, list)| list)
        .filter(|list| *list != kNoProgramListId)
}

/// How many programs the list `list` holds (`ProgramListInfo::programCount`).
///
/// # Safety
/// As [`program_list_of`].
unsafe fn program_count(info: &ComPtr<IUnitInfo>, list: ProgramListID) -> Option<i32> {
    // SAFETY: as the caller promises.
    let count = reported::count(unsafe { info.getProgramListCount() }, reported::MAX_UNITS);
    // SAFETY: as the caller promises; each query writes into a zeroed local.
    let lists = (0..count).filter_map(|index| unsafe {
        let mut entry: ProgramListInfo = core::mem::zeroed();
        ok(info.getProgramListInfo(index, &raw mut entry)).then_some(entry)
    });
    lists
        .map(|entry| (entry.id, entry.programCount))
        .find(|(id, _)| *id == list)
        .map(|(_, count)| reported::count(count, reported::MAX_PROGRAMS))
}

/// Program names of `unit`, following the VST3 unit documentation: the unit names a program
/// list, the list has a program count, and each program index has a name (an unreadable name
/// stays empty). `None` without `IUnitInfo`, a list for the unit, or that list's entry.
fn unit_program_names(controller: &ComPtr<IEditController>, unit: UnitID) -> Option<Vec<String>> {
    let info = controller.cast::<IUnitInfo>()?;
    // SAFETY: called on the plugin main thread with the controller's own `IUnitInfo`.
    let list = unsafe { program_list_of(&info, unit) }?;
    // SAFETY: as above.
    let count = unsafe { program_count(&info, list) }?;
    let name_of = |program: i32| {
        let mut name: String128 = [0; 128];
        // SAFETY: as above; `name` is the 128-unit buffer the call writes into.
        let read = unsafe { ok(info.getProgramName(list, program, &raw mut name)) };
        if read {
            tchar_to_string(&name)
        } else {
            String::new()
        }
    };
    Some((0..count).map(name_of).collect())
}

impl Vst3Controller {
    /// [`Self::restore_state`], then the latency is read again on an active instance, whether
    /// the load worked or not: a plug-in may change its latency with a new state (or while
    /// rolling back) without announcing it. A changed value is reported as
    /// [`HostEvent::LatencyChanged`] right away (the legacy host re-read it after every preset
    /// attempt).
    fn restore_state_and_latency(
        &mut self,
        state: &PluginState,
        checked: bool,
    ) -> Result<(), PluginError> {
        let before = self.core.latency.load(Ordering::Acquire);
        let result = self.restore_state(state, checked);
        if self.core.active.load(Ordering::Acquire) && !self.core.is_poisoned() {
            self.core.refresh_latency_and_tail();
        }
        if self.core.latency.load(Ordering::Acquire) != before {
            self.emit(HostEvent::LatencyChanged);
        }
        result
    }

    /// `load_state` / `load_state_checked`: component `setState`, controller
    /// `setComponentState` and `setState`; with `checked`, a refusal ends the load with
    /// [`PluginError::Rejected`] (Steinberg preset loader order and checks).
    fn restore_state(&mut self, state: &PluginState, checked: bool) -> Result<(), PluginError> {
        self.check_thread();
        if state.format != PluginFormatKind::Vst3 {
            return Err(PluginError::InvalidState(format!(
                "{:?} state given to a VST3 plugin",
                state.format
            )));
        }
        if self.core.is_poisoned() {
            return Err(self.crashed());
        }
        let blob = Vst3StateBlob::decode(&state.data)
            .ok_or_else(|| PluginError::InvalidState("not a VST3PluginState container".into()))?;
        let component_stream = blob.component.as_deref().map(MemoryStream::with_bytes);
        if let Some(stream) = &component_stream {
            let ptr = stream.as_ptr();
            // SAFETY: the stream outlives the call.
            let result = self
                .core
                .guarded(|| unsafe { self.core.component.setState(ptr) });
            refused(checked, result, "component", false)?;
        }
        if let Some(controller) = self.core.controller.as_ref() {
            if let Some(stream) = &component_stream {
                stream.rewind();
                let ptr = stream.as_ptr();
                // SAFETY: as above.
                let result = self
                    .core
                    .guarded(|| unsafe { controller.setComponentState(ptr) });
                refused(checked, result, "controller component", true)?;
            }
            if let Some(bytes) = blob.controller.as_deref() {
                let stream = MemoryStream::with_bytes(bytes);
                let ptr = stream.as_ptr();
                // SAFETY: as above.
                let result = self.core.guarded(|| unsafe { controller.setState(ptr) });
                refused(checked, result, "controller", true)?;
            }
        }
        if self.core.is_poisoned() {
            return Err(self.crashed());
        }
        self.last_state = Some(state.data.clone());
        Ok(())
    }

    pub(crate) fn new(
        core: Arc<Vst3Core>,
        descriptor: PluginDescriptor,
        shared: Arc<EditShared>,
        from_processor: hyperion_rt::spsc::Consumer<FromProcessor>,
    ) -> Self {
        let ParamList {
            params,
            bypass,
            program,
        } = core
            // A fault poisons the instance; the caller reports it.
            .guarded(|| read_params(core.controller.as_ref()))
            .unwrap_or_default();
        let mut controller = Self {
            core,
            descriptor,
            params,
            index: std::collections::HashMap::new(),
            values: Vec::new(),
            host_written: std::collections::HashSet::new(),
            bypass,
            program,
            disabled_outputs: 0,
            declared_outputs: Vec::new(),
            event_inputs: 0,
            event_outputs: 0,
            shared,
            from_processor,
            handler: None,
            last_open: None,
            notices: crate::ParamNotices::default(),
            owner: std::thread::current().id(),
            last_state: None,
            last_idle: Instant::now(),
            crash_reported: false,
        };
        controller.reindex();
        controller
    }

    /// Rebuilds the id index and the value cache after `params` changed.
    fn reindex(&mut self) {
        self.index = self
            .params
            .iter()
            .enumerate()
            .map(|(i, p)| (p.id.0, i))
            .collect();
        // The old values belong to the old list.
        self.values.clear();
        self.values = self.read_values();
    }

    /// The edit controller's current value of every parameter, in `params` order. One it does
    /// not report as a number keeps the last known value.
    fn read_values(&self) -> Vec<f64> {
        let Some(controller) = self.core.controller.as_ref() else {
            return vec![0.0; self.params.len()];
        };
        self.params
            .iter()
            .enumerate()
            .map(|(i, p)| {
                self.core
                    // SAFETY: plain query on the plugin main thread.
                    .guarded(|| unsafe { controller.getParamNormalized(p.id.0) })
                    .and_then(normalized)
                    .or_else(|| self.values.get(i).copied())
                    .unwrap_or(p.default_normalized)
            })
            .collect()
    }

    /// Records a value the host already knows about.
    fn note_value(&mut self, id: ParamID, value: f64) {
        if let Some(slot) = self.index.get(&id).and_then(|&i| self.values.get_mut(i)) {
            *slot = value;
        }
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

    /// Debug check of the VST3 threading rule: controller calls happen on the thread that created
    /// the instance (the plugin main thread).
    fn check_thread(&self) {
        debug_assert_eq!(
            std::thread::current().id(),
            self.owner,
            "VST3 controller used off the plugin main thread"
        );
    }

    /// `true` when the edit controller is a separate object connected through connection points.
    pub fn has_separate_controller(&self) -> bool {
        self.core.has_separate_controller()
    }

    /// Bundle or file the plugin was loaded from.
    pub fn module_path(&self) -> &std::path::Path {
        self.core.module().path()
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

    fn state_of(&self, component: bool) -> Option<Vec<u8>> {
        let stream = MemoryStream::default();
        let ptr = stream.as_ptr();
        let result = if component {
            self.core
                // SAFETY: the stream outlives the call.
                .guarded(|| unsafe { self.core.component.getState(ptr) })?
        } else {
            let controller = self.core.controller.as_ref()?;
            self.core
                // SAFETY: as above.
                .guarded(|| unsafe { controller.getState(ptr) })?
        };
        ok(result).then(|| stream.bytes())
    }

    /// The last state saved or loaded holds a component part.
    fn has_component_state(&self) -> bool {
        self.last_state
            .as_deref()
            .and_then(Vst3StateBlob::decode)
            .is_some_and(|blob| blob.component.is_some())
    }
}

impl PluginController for Vst3Controller {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn params(&self) -> &[ParamInfo] {
        &self.params
    }

    fn param_value(&self, id: ParamId) -> f64 {
        self.check_thread();
        let read = self.core.controller.as_ref().and_then(|c| {
            // SAFETY: plain query.
            let value = self
                .core
                .guarded(|| unsafe { c.getParamNormalized(id.0) })?;
            // Not a number: the last known value.
            normalized(value).or_else(|| self.values.get(*self.index.get(&id.0)?).copied())
        });
        read.unwrap_or(0.0)
    }

    fn format_param(&self, id: ParamId, normalized: f64) -> String {
        self.check_thread();
        if let Some(controller) = self.core.controller.as_ref() {
            let mut text: String128 = [0; 128];
            // SAFETY: valid out-pointer to a 128-character buffer.
            let result = self.core.guarded(|| unsafe {
                controller.getParamStringByValue(id.0, normalized, &raw mut text)
            });
            if result.is_some_and(ok) {
                return tchar_to_string(&text);
            }
        }
        format!("{normalized:.3}")
    }

    fn parse_param(&self, id: ParamId, text: &str) -> Option<f64> {
        self.check_thread();
        let controller = self.core.controller.as_ref()?;
        // A `String128` holds 127 characters and the terminator.
        let mut chars: String128 = [0; 128];
        copy_to_tchar(text.trim(), &mut chars);
        let mut value = 0.0;
        // SAFETY: a terminated 128-character buffer and a valid out-pointer, both live for the
        // call.
        let result = self.core.guarded(|| unsafe {
            controller.getParamValueByString(id.0, chars.as_mut_ptr(), &raw mut value)
        });
        (result.is_some_and(ok) && value.is_finite()).then(|| value.clamp(0.0, 1.0))
    }

    fn save_state(&mut self) -> Result<PluginState, PluginError> {
        self.check_thread();
        if !self.core.is_poisoned() {
            let blob = Vst3StateBlob {
                component: self.state_of(true),
                controller: self.state_of(false),
            };
            if !self.core.is_poisoned() {
                // A plug-in that gave its component state before and gives none now: without it
                // the save would replace the good settings with nothing.
                if blob.component.is_none() && self.has_component_state() {
                    return Err(PluginError::Rejected(
                        "the plug-in did not give its state".into(),
                    ));
                }
                self.last_state = Some(blob.encode());
            }
        }
        // A crashed plugin keeps its last known state (legacy behaviour).
        let data = self.last_state.clone().ok_or_else(|| self.crashed())?;
        Ok(PluginState {
            format: PluginFormatKind::Vst3,
            data,
        })
    }

    fn load_state(&mut self, state: &PluginState) -> Result<(), PluginError> {
        let _inside = self.inside();
        self.notices.mark_state_touched();
        self.restore_state_and_latency(state, false)
    }

    fn load_state_checked(&mut self, state: &PluginState) -> Result<(), PluginError> {
        let _inside = self.inside();
        self.notices.mark_state_touched();
        self.restore_state_and_latency(state, true)
    }

    fn load_preset_file(&mut self, path: &std::path::Path) -> Result<PluginState, PluginError> {
        self.notices.mark_state_touched();
        let preset = crate::legacy::vst3_preset::load(path)
            .map_err(|e| PluginError::InvalidState(e.to_string()))?;
        let state = crate::presets::vst3_preset_state(&self.descriptor, &preset)
            .map_err(|e| PluginError::InvalidState(e.to_string()))?;
        let previous = self.save_state()?;
        if let Err(e) = self.restore_state_and_latency(&state, true) {
            let _ = self.restore_state_and_latency(&previous, false);
            return Err(e);
        }
        self.save_state()
    }

    fn has_editor(&self) -> bool {
        self.descriptor.has_editor
    }

    fn open_editor(&mut self, parent: ParentWindow) -> Result<Box<dyn PluginEditor>, PluginError> {
        self.check_thread();
        if self.core.is_poisoned() {
            return Err(self.crashed());
        }
        let _inside = self.inside();
        // What the user does in the editor may not all reach the event stream.
        self.notices.mark_state_touched();
        let mut clock = OpenClock::start();
        let opened = Vst3Editor::open(
            Arc::clone(&self.core),
            Arc::clone(&self.shared),
            parent,
            &mut clock,
        );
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
        // Events the plug-in raised that no idle delivered yet count too.
        let waiting = self.shared.pending();
        self.notices.take_state_touched() || waiting
    }

    fn idle(&mut self) {
        self.check_thread();
        self.last_idle = Instant::now();
        lock(&self.shared.to_processor).flush();
        while let Some(message) = self.from_processor.pop() {
            let (change, report) = match message {
                FromProcessor::Output(change) => (change, true),
                FromProcessor::Automation(change) => {
                    self.host_written.insert(change.id);
                    (change, false)
                }
                FromProcessor::Echo(change) => (change, false),
            };
            if let Some(controller) = self.core.controller.as_ref() {
                // SAFETY: plain call on the plugin main thread.
                self.core
                    .guarded(|| unsafe { controller.setParamNormalized(change.id, change.value) });
            }
            self.note_value(change.id, change.value);
            if report {
                self.emit(HostEvent::ParamChanged(ParamId(change.id), change.value));
            }
        }
        if self.core.notices_lost.swap(false, Ordering::AcqRel) {
            self.emit(HostEvent::ParamValuesChanged);
        }
        let flags = self.shared.restart_flags.swap(0, Ordering::AcqRel);
        if flags & RestartFlags_::kLatencyChanged != 0 {
            self.core.refresh_latency_and_tail();
        }
        if flags & RestartFlags_::kParamTitlesChanged != 0 {
            // A fault while reading leaks the partial list (no destructors run) and poisons the
            // instance; the previous list stays.
            if let Some(list) = self
                .core
                .guarded(|| read_params(self.core.controller.as_ref()))
            {
                self.params = list.params;
                self.bypass = list.bypass;
                self.program = list.program;
                self.reindex();
                self.emit(HostEvent::ParamsChanged);
            }
        } else if flags & RestartFlags_::kParamValuesChanged != 0 {
            // The plugin changed values on its own (program change, linked parameters, state
            // recall): report every value that differs from what the host last knew. The edit
            // controller already has the host's own edits (`setParamNormalized` is synchronous),
            // so nothing the host set is pulled back.
            let now = self.read_values();
            let changed: Vec<(ParamId, f64)> = self
                .params
                .iter()
                .zip(&now)
                .zip(&self.values)
                .filter(|((_, new), old)| (**new - **old).abs() > 1e-12)
                // What the host wrote (perhaps quantised by the plugin) is not the plugin's change.
                .filter(|((p, _), _)| !self.host_written.contains(&p.id.0))
                .map(|((p, new), _)| (p.id, *new))
                .collect();
            self.host_written.clear();
            if !self.core.is_poisoned() {
                self.values = now;
                for (id, value) in changed {
                    self.emit(HostEvent::ParamChanged(id, value));
                }
            }
        }
        if flags & RestartFlags_::kMidiCCAssignmentChanged != 0 {
            self.core.guarded(|| self.core.rebuild_midi_map());
        }
        loop {
            let event = lock(&self.shared.events).pop_front();
            let Some(event) = event else { break };
            if let HostEvent::ParamChanged(id, value) = event {
                self.note_value(id.0, value);
            }
            self.emit(event);
        }
        self.report_crash();
    }

    fn set_param_value(&mut self, id: ParamId, normalized: f64) -> Result<(), PluginError> {
        self.check_thread();
        if self.core.is_poisoned() {
            return Err(self.crashed());
        }
        let normalized = if normalized.is_finite() {
            normalized.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let controller = self
            .core
            .controller
            .as_ref()
            .ok_or(PluginError::Unsupported)?;
        self.core
            // SAFETY: plain call on the plugin main thread.
            .guarded(|| unsafe { controller.setParamNormalized(id.0, normalized) })
            .ok_or_else(|| self.crashed())?;
        self.host_written.insert(id.0);
        self.notices.mark_state_touched();
        lock(&self.shared.to_processor).send(ParamChange {
            id: id.0,
            value: normalized,
        });
        // The component (its DSP and its saved state) takes it in the next processed block: a
        // resting engine runs one.
        self.shared.host_edit_wake.store(true, Ordering::Relaxed);
        self.note_value(id.0, normalized);
        Ok(())
    }

    fn set_bypassed(&mut self, bypassed: bool) -> Result<(), PluginError> {
        let id = self.bypass.ok_or(PluginError::Unsupported)?;
        self.set_param_value(ParamId(id), if bypassed { 1.0 } else { 0.0 })
    }

    /// The program list of the program-change parameter's unit; without one, that parameter's
    /// value strings (one per step).
    fn programs(&self) -> Vec<String> {
        self.check_thread();
        let (Some(program), Some(controller)) = (self.program, self.core.controller.as_ref())
        else {
            return Vec::new();
        };
        if let Some(names) = self
            .core
            .guarded(|| unit_program_names(controller, program.unit))
            .flatten()
            .filter(|names| !names.is_empty())
        {
            return names;
        }
        // A discrete VST3 parameter has `stepCount + 1` values at `step / stepCount`.
        let steps = f64::from(program.steps);
        (0..=reported::count(program.steps, reported::MAX_PROGRAMS))
            .map(|step| self.format_param(ParamId(program.id), f64::from(step) / steps))
            .collect()
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a rounded, clamped step index"
    )]
    fn current_program(&self) -> Option<usize> {
        let program = self.program?;
        let value = self.param_value(ParamId(program.id)).clamp(0.0, 1.0);
        Some((value * f64::from(program.steps)).round() as usize)
    }

    fn disabled_output_buses(&self) -> usize {
        self.disabled_outputs
    }

    fn output_buses(&self) -> Vec<hyperion_core::BusInfo> {
        if self.declared_outputs.is_empty() {
            self.descriptor.layout.outputs.clone()
        } else {
            self.declared_outputs.clone()
        }
    }

    fn mpe_profile(&self) -> crate::mpe::MpeProfile {
        if self.event_inputs == 0 {
            return crate::mpe::MpeProfile::no_midi();
        }
        let mut profile = crate::mpe::MpeProfile::vst3(&self.params, |channel, controller| {
            self.core.midi_param(channel, usize::from(controller))
        });
        profile.native_tuning = self.core.note_tuning.load(Ordering::Relaxed);
        profile
    }

    /// Sets the program-change parameter to `index / steps` on the controller and the processor.
    fn set_program(&mut self, index: usize) -> Result<PluginState, PluginError> {
        let program = self.program.ok_or(PluginError::Unsupported)?;
        let step = i32::try_from(index)
            .ok()
            .filter(|&i| i <= program.steps)
            .ok_or_else(|| PluginError::Rejected(format!("no program {index}")))?;
        self.set_param_value(
            ParamId(program.id),
            f64::from(step) / f64::from(program.steps),
        )?;
        self.save_state()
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

    fn is_crashed(&self) -> bool {
        self.core.is_poisoned()
    }

    fn next_idle_deadline(&self) -> Option<Instant> {
        if self.core.is_poisoned() {
            // The crash is reported by the next idle.
            return (!self.crash_reported).then_some(self.last_idle);
        }
        self.shared
            .pending()
            .then(|| self.last_idle + PENDING_RETRY)
    }

    fn set_idle_waker(&mut self, waker: IdleWaker) {
        self.shared.waker.set(waker);
    }

    fn has_midi_output(&self) -> bool {
        self.event_outputs > 0
    }

    fn editor_wake(&self) -> Option<Arc<std::sync::atomic::AtomicBool>> {
        Some(Arc::clone(&self.shared.process_wanted))
    }

    fn host_edit_wake(&self) -> Option<Arc<std::sync::atomic::AtomicBool>> {
        Some(Arc::clone(&self.shared.host_edit_wake))
    }

    fn host_edits_in_flight(&mut self) -> bool {
        self.check_thread();
        if self.core.is_poisoned() || !self.core.processing.load(Ordering::Acquire) {
            return false;
        }
        let in_flight = {
            let mut queue = lock(&self.shared.to_processor);
            queue.flush();
            queue.waiting() > 0 || queue.pushed() != self.core.delivered.load(Ordering::Acquire)
        };
        if in_flight {
            self.shared.host_edit_wake.store(true, Ordering::Relaxed);
        }
        in_flight
    }

    fn accepts_midi(&self) -> bool {
        self.event_inputs > 0
    }

    fn poison(&mut self) {
        self.core.poison(Fault {
            code: HOST_POISONED,
        });
    }

    fn run_shielded(&mut self, call: &mut dyn FnMut()) -> Result<(), PluginError> {
        self.check_thread();
        self.core.guarded(&mut *call).ok_or_else(|| self.crashed())
    }
}

/// With `checked`, a state the plug-in refused (`setState` result other than `kResultOk`; a fault
/// is reported separately through poisoning).
///
/// With `optional`, `kNotImplemented` is no refusal: an edit controller that keeps no state of
/// its own answers so (single-component plug-ins built with common frameworks do, for
/// `setComponentState` and `setState`), and the Steinberg preset loader accepts it too. Seen on
/// installed plug-ins, whose every checked load (preset files, `presets::apply_state`) failed.
fn refused(
    checked: bool,
    result: Option<vst3::Steinberg::tresult>,
    part: &str,
    optional: bool,
) -> Result<(), PluginError> {
    match result {
        Some(r) if optional && r == vst3::Steinberg::kNotImplemented => Ok(()),
        Some(r) if checked && r != vst3::Steinberg::kResultOk => Err(PluginError::Rejected(
            format!("the plug-in refused the {part} state ({r})"),
        )),
        _ => Ok(()),
    }
}
