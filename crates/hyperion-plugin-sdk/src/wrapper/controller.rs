//! The controller half: `IEditController` and `IConnectionPoint` over the parameter table.
//! Runs on the host's UI thread only (no RT code here).

use std::ffi::{CStr, c_char};
use std::marker::PhantomData;
use std::sync::{Arc, Mutex};

use vst3::Steinberg::Vst::{
    CtrlNumber, IComponentHandler, IComponentHandlerTrait, IConnectionPoint, IConnectionPointTrait,
    IEditController, IEditControllerTrait, IMessage, IMidiMapping, IMidiMappingTrait, ParamID,
    ParameterInfo, ParameterInfo_::ParameterFlags_ as Flag, RestartFlags_, String128, TChar,
};
use vst3::Steinberg::{
    FUnknown, IBStream, IPlugView, IPluginBaseTrait, int16, int32, kInvalidArgument, kResultFalse,
    kResultOk, kResultTrue, tresult,
};
use vst3::{Class, ComPtr, ComRef, ComWrapper};

use super::component::values_from_state;
use super::{
    Link, MSG_LATENCY, MSG_MONITOR, Spec, copy_wstring, lock, read_message, read_stream,
    read_wstring, swap, view,
};
use crate::editor::{Monitor, WeakMonitor};
use crate::events::{MIDI_BASE, MIDI_SLOTS, midi_param_id, unit};
use crate::state::StateEnvelope;
use crate::{ParamFlags, ParamInfo, ParamKind, Plugin};

pub(crate) fn create<P: Plugin>() -> Option<ComPtr<FUnknown>> {
    let spec = Spec::of::<P>()?;
    let values = Mutex::new(spec.defaults());
    let midi = Mutex::new(
        (0..spec.midi_param_count())
            .map(|i| midi_default(i as u32))
            .collect(),
    );
    ComWrapper::new(Controller::<P> {
        shared: Arc::new(Shared {
            spec,
            values,
            handler: Mutex::new(None),
            monitor: Mutex::new(None),
        }),
        midi,
        link: Link::default(),
        _plugin: PhantomData,
    })
    .to_com_ptr::<FUnknown>()
}

/// What the controller and its windows use together. A window can outlive the controller.
pub(super) struct Shared {
    pub(super) spec: Arc<Spec>,
    /// Normalized values.
    pub(super) values: Mutex<Vec<f64>>,
    pub(super) handler: Mutex<Option<ComPtr<IComponentHandler>>>,
    /// The live signals of the audio side, once it told where they are.
    pub(super) monitor: Mutex<Option<WeakMonitor>>,
}

pub(crate) struct Controller<P> {
    shared: Arc<Shared>,
    /// Normalized values of the hidden MIDI parameters.
    midi: Mutex<Vec<f64>>,
    link: Link,
    _plugin: PhantomData<fn() -> P>,
}

impl<P: Plugin> Class for Controller<P> {
    type Interfaces = (IEditController, IConnectionPoint, IMidiMapping);
}

impl<P> Controller<P> {
    fn param(&self, id: ParamID) -> Option<(usize, &ParamInfo)> {
        let index = self.shared.spec.table.index_of_id(id)?;
        Some((index, self.shared.spec.table.get(index)?))
    }

    /// The slot of a hidden MIDI parameter.
    fn midi_slot(&self, id: ParamID) -> Option<usize> {
        let slot = id.checked_sub(MIDI_BASE)? as usize;
        (slot < self.shared.spec.midi_param_count()).then_some(slot)
    }

    fn restart(&self, flags: int32) {
        if let Some(handler) = lock(&self.shared.handler).clone() {
            // SAFETY: the host's handler is valid while installed (we hold a reference).
            unsafe { handler.restartComponent(flags) };
        }
    }
}

/// The default of hidden MIDI parameter `slot`: pitch bend centred, everything else 0.
fn midi_default(slot: u32) -> f64 {
    if slot % MIDI_SLOTS == 129 { 0.5 } else { 0.0 }
}

/// The name of hidden MIDI parameter `slot` ("CC 74 Ch 1", "Pitch Bend Ch 1").
fn midi_name(slot: u32) -> String {
    let channel = slot / MIDI_SLOTS + 1;
    match slot % MIDI_SLOTS {
        128 => format!("Aftertouch Ch {channel}"),
        129 => format!("Pitch Bend Ch {channel}"),
        cc => format!("CC {cc} Ch {channel}"),
    }
}

/// The text of a hidden MIDI parameter's value (7-bit for controllers, -1..1 for pitch bend).
fn midi_text(slot: u32, value: f64) -> String {
    if slot % MIDI_SLOTS == 129 {
        format!("{:+.3}", value.mul_add(2.0, -1.0))
    } else {
        format!("{:.0}", value * 127.0)
    }
}

fn vst3_flags(p: &ParamInfo) -> int32 {
    let mut flags = 0;
    if p.flags.contains(ParamFlags::AUTOMATABLE) {
        flags |= Flag::kCanAutomate as int32;
    }
    if p.flags.contains(ParamFlags::READ_ONLY) {
        flags |= Flag::kIsReadOnly as int32;
    }
    if p.flags.contains(ParamFlags::HIDDEN) {
        flags |= Flag::kIsHidden as int32;
    }
    if p.flags.contains(ParamFlags::BYPASS) {
        flags |= Flag::kIsBypass as int32;
    }
    if matches!(p.kind, ParamKind::Choice(_)) {
        flags |= Flag::kIsList as int32;
    }
    flags
}

impl<P: Plugin> IPluginBaseTrait for Controller<P> {
    unsafe fn initialize(&self, context: *mut FUnknown) -> tresult {
        self.link.set_host(context);
        kResultOk
    }

    unsafe fn terminate(&self) -> tresult {
        self.link.clear();
        swap(&self.shared.handler, None);
        kResultOk
    }
}

impl<P: Plugin> IEditControllerTrait for Controller<P> {
    unsafe fn setComponentState(&self, stream: *mut IBStream) -> tresult {
        let Some(state) = read_stream(stream).and_then(|b| StateEnvelope::decode(&b).ok()) else {
            return kResultFalse;
        };
        *lock(&self.shared.values) = values_from_state(&self.shared.spec, &state);
        kResultOk
    }

    unsafe fn setState(&self, _stream: *mut IBStream) -> tresult {
        // The controller keeps no state of its own.
        kResultOk
    }

    unsafe fn getState(&self, _stream: *mut IBStream) -> tresult {
        kResultOk
    }

    unsafe fn getParameterCount(&self) -> int32 {
        (self.shared.spec.table.len() + self.shared.spec.midi_param_count()) as int32
    }

    unsafe fn getParameterInfo(&self, index: int32, info: *mut ParameterInfo) -> tresult {
        let Ok(index) = usize::try_from(index) else {
            return kInvalidArgument;
        };
        if info.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: a non-null out-pointer from the host.
        let info = unsafe { &mut *info };
        let Some(p) = self.shared.spec.table.get(index) else {
            let slot = index - self.shared.spec.table.len();
            if slot >= self.shared.spec.midi_param_count() {
                return kInvalidArgument;
            }
            let slot = slot as u32;
            info.id = MIDI_BASE + slot;
            let name = midi_name(slot);
            copy_wstring(&name, &mut info.title);
            copy_wstring(&name, &mut info.shortTitle);
            copy_wstring("", &mut info.units);
            info.stepCount = 0;
            info.defaultNormalizedValue = midi_default(slot);
            info.unitId = 0;
            info.flags = Flag::kIsHidden as int32;
            return kResultOk;
        };
        info.id = p.param_id();
        copy_wstring(p.name, &mut info.title);
        copy_wstring(
            if p.short_name.is_empty() {
                p.name
            } else {
                p.short_name
            },
            &mut info.shortTitle,
        );
        copy_wstring(p.unit, &mut info.units);
        info.stepCount = p.step_count();
        info.defaultNormalizedValue = p.to_normalized(p.default);
        info.unitId = 0;
        info.flags = vst3_flags(p);
        kResultOk
    }

    unsafe fn getParamStringByValue(
        &self,
        id: ParamID,
        value: f64,
        string: *mut String128,
    ) -> tresult {
        if string.is_null() {
            return kInvalidArgument;
        }
        let text = if let Some((_, p)) = self.param(id) {
            p.format(p.to_plain(value))
        } else if let Some(slot) = self.midi_slot(id) {
            midi_text(slot as u32, value)
        } else {
            return kInvalidArgument;
        };
        // SAFETY: a non-null out-pointer to 128 UTF-16 units.
        copy_wstring(&text, unsafe { &mut *string });
        kResultOk
    }

    unsafe fn getParamValueByString(
        &self,
        id: ParamID,
        string: *mut TChar,
        value: *mut f64,
    ) -> tresult {
        let Some((_, p)) = self.param(id) else {
            return kInvalidArgument;
        };
        // SAFETY: the host passes a NUL-terminated UTF-16 string (at most a `String128`).
        let Some(text) = (unsafe { read_wstring(string, 128) }) else {
            return kInvalidArgument;
        };
        let Some(plain) = p.parse(&text) else {
            return kResultFalse;
        };
        if value.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: a non-null out-pointer from the host.
        unsafe { *value = p.to_normalized(plain) };
        kResultOk
    }

    unsafe fn normalizedParamToPlain(&self, id: ParamID, value: f64) -> f64 {
        self.param(id).map_or(value, |(_, p)| p.to_plain(value))
    }

    unsafe fn plainParamToNormalized(&self, id: ParamID, plain: f64) -> f64 {
        self.param(id)
            .map_or(plain, |(_, p)| p.to_normalized(plain))
    }

    unsafe fn getParamNormalized(&self, id: ParamID) -> f64 {
        if let Some((i, _)) = self.param(id) {
            lock(&self.shared.values).get(i).copied().unwrap_or(0.0)
        } else if let Some(slot) = self.midi_slot(id) {
            lock(&self.midi).get(slot).copied().unwrap_or(0.0)
        } else {
            0.0
        }
    }

    unsafe fn setParamNormalized(&self, id: ParamID, value: f64) -> tresult {
        let value = unit(value).unwrap_or(0.0);
        let slot = if let Some((i, _)) = self.param(id) {
            lock(&self.shared.values).get_mut(i).map(|s| *s = value)
        } else if let Some(slot) = self.midi_slot(id) {
            lock(&self.midi).get_mut(slot).map(|s| *s = value)
        } else {
            None
        };
        if slot.is_some() {
            kResultOk
        } else {
            kInvalidArgument
        }
    }

    unsafe fn setComponentHandler(&self, handler: *mut IComponentHandler) -> tresult {
        // SAFETY: the host passes its handler (valid for the call) or null; `to_com_ptr` adds the
        // reference we keep.
        let handler = unsafe { ComRef::from_raw(handler) }.map(|h| h.to_com_ptr());
        swap(&self.shared.handler, handler);
        kResultOk
    }

    unsafe fn createView(&self, name: *const c_char) -> *mut IPlugView {
        // SAFETY: the host passes a NUL-terminated string, or null (checked first).
        if name.is_null() || unsafe { CStr::from_ptr(name) } != c"editor" {
            return std::ptr::null_mut();
        }
        view::create::<P>(&self.shared)
    }
}

impl<P: Plugin> IConnectionPointTrait for Controller<P> {
    unsafe fn connect(&self, other: *mut IConnectionPoint) -> tresult {
        self.link.connect(other)
    }

    unsafe fn disconnect(&self, _other: *mut IConnectionPoint) -> tresult {
        self.link.disconnect()
    }

    unsafe fn notify(&self, message: *mut IMessage) -> tresult {
        match read_message(message, c"frames") {
            Some((id, _)) if id == MSG_LATENCY.to_bytes() => {
                self.restart(RestartFlags_::kLatencyChanged as int32);
                kResultOk
            }
            Some((id, _)) if id == MSG_MONITOR.to_bytes() => {
                let number = read_message(message, c"number").map_or(0, |(_, n)| n);
                *lock(&self.shared.monitor) = Monitor::find(number);
                kResultOk
            }
            Some(_) => kResultFalse,
            None => kInvalidArgument,
        }
    }
}

impl<P: Plugin> IMidiMappingTrait for Controller<P> {
    unsafe fn getMidiControllerAssignment(
        &self,
        bus: int32,
        channel: int16,
        controller: CtrlNumber,
        id: *mut ParamID,
    ) -> tresult {
        let Some(param) = (bus == 0)
            .then(|| midi_param_id(self.shared.spec.midi_channels(), channel, controller))
            .flatten()
        else {
            return kResultFalse;
        };
        if id.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: a non-null out-pointer from the host.
        unsafe { *id = param };
        kResultTrue
    }
}
