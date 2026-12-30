//! VST3 test plugin module exporting one gain effect whose component keeps its own parameter
//! values: a controller edit reaches the component's state only through the parameter changes
//! of a processed block, as in real plug-ins whose DSP and controller are apart.
#![allow(
    clippy::cast_possible_truncation,
    clippy::unnecessary_cast,
    reason = "test fixture: VST3 sizes and enum constants are small"
)]

#[allow(
    dead_code,
    reason = "this module exports only the split-state gain fixture"
)]
#[path = "common/vst3_fixture.rs"]
mod fixture;

use std::ffi::c_void;

use fixture::{AUDIO_MODULE_CLASS, SPLIT_GAIN_CID, copy_cstring};
use vst3::Steinberg::{
    FIDString, IPluginFactory, IPluginFactoryTrait, PClassInfo, PClassInfo_::ClassCardinality_,
    PFactoryInfo, int32, kInvalidArgument, kResultOk, tresult,
};
use vst3::{Class, ComPtr, ComWrapper};

/// Version-1 factory with the one class.
struct Factory;

impl Class for Factory {
    type Interfaces = (IPluginFactory,);
}

impl IPluginFactoryTrait for Factory {
    unsafe fn getFactoryInfo(&self, info: *mut PFactoryInfo) -> tresult {
        if info.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: valid out-pointer from the host.
        let info = unsafe { &mut *info };
        copy_cstring("HyperION Test Split", &mut info.vendor);
        copy_cstring("", &mut info.url);
        copy_cstring("", &mut info.email);
        info.flags = 0;
        kResultOk
    }

    unsafe fn countClasses(&self) -> int32 {
        1
    }

    unsafe fn getClassInfo(&self, index: int32, info: *mut PClassInfo) -> tresult {
        if index != 0 || info.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: valid out-pointer from the host.
        let info = unsafe { &mut *info };
        info.cid = SPLIT_GAIN_CID;
        info.cardinality = ClassCardinality_::kManyInstances as int32;
        copy_cstring(AUDIO_MODULE_CLASS, &mut info.category);
        copy_cstring("HyperION Test Split Gain", &mut info.name);
        kResultOk
    }

    unsafe fn createInstance(
        &self,
        cid: FIDString,
        iid: FIDString,
        obj: *mut *mut c_void,
    ) -> tresult {
        // SAFETY: forwarded host arguments.
        unsafe { fixture::create_instance(cid, iid, obj, &[SPLIT_GAIN_CID]) }
    }
}

/// Windows module entry.
#[cfg(target_os = "windows")]
#[unsafe(no_mangle)]
extern "system" fn InitDll() -> bool {
    true
}

/// Windows module exit.
#[cfg(target_os = "windows")]
#[unsafe(no_mangle)]
extern "system" fn ExitDll() -> bool {
    true
}

/// The module's factory (a new reference per call).
#[unsafe(no_mangle)]
extern "system" fn GetPluginFactory() -> *mut IPluginFactory {
    ComWrapper::new(Factory)
        .to_com_ptr::<IPluginFactory>()
        .map_or(core::ptr::null_mut(), ComPtr::into_raw)
}
