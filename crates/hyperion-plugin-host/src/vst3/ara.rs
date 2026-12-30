//! ARA discovery in VST3 modules: the module's ARA main factory class and its `IMainFactory`.
//!
//! Written from the public ARA SDK header `ARAVST3.h`: a module that offers ARA lists a class of
//! category `"ARA Main Factory Class"`; creating that class for the `IMainFactory` interface
//! gives an object whose only method beyond `FUnknown` returns the module's `ARAFactory`.

use std::ffi::c_void;

use vst3::Steinberg::{IPluginFactoryTrait, TUID, kResultOk};

use super::factory::Vst3ClassInfo;
use super::module::Vst3Module;
use crate::PluginError;
use crate::ara::{self, AraFactoryInfo, RawFactory};

/// `ARA::IMainFactory` virtual table: the three `FUnknown` entries, then `getFactory`.
#[repr(C)]
#[allow(
    dead_code,
    reason = "the FUnknown slots are only there to place getFactory"
)]
struct MainFactoryVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const TUID, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_factory: unsafe extern "system" fn(*mut c_void) -> *const RawFactory,
}

/// A COM object: its first word points at the virtual table.
#[repr(C)]
struct MainFactoryObject {
    vtbl: *const MainFactoryVtbl,
}

/// The module's ARA main factory class, `None` when the module offers no ARA.
pub(crate) fn main_factory_class(classes: &[Vst3ClassInfo]) -> Option<&Vst3ClassInfo> {
    classes
        .iter()
        .find(|c| c.category == ara::VST3_MAIN_FACTORY_CLASS)
}

/// The ARA factory record of `module` through its main factory class (`None` without one).
/// The record lives as long as the module stays loaded (SDK rule).
pub(crate) fn main_factory_record(
    module: &Vst3Module,
    classes: &[Vst3ClassInfo],
) -> Result<Option<*const ara::RawFactory>, PluginError> {
    let Some(class) = main_factory_class(classes) else {
        return Ok(None);
    };
    let [a, b, c, d] = ara::VST3_MAIN_FACTORY_IID;
    let iid: TUID = vst3::uid(a, b, c, d);
    let cid = class.cid;
    let read = module.guarded("ARA main factory", || {
        let mut obj: *mut c_void = std::ptr::null_mut();
        // SAFETY: `cid` and `iid` are 16-byte ids that outlive the call; `obj` is a writable
        // out-pointer. The factory pointer stays valid while `module` is loaded.
        let result = unsafe {
            module
                .factory()
                .createInstance(cid.as_ptr(), iid.as_ptr(), &raw mut obj)
        };
        if result != kResultOk || obj.is_null() {
            return Err(PluginError::LoadFailed(format!(
                "{}: the ARA main factory class could not be created ({result})",
                class.name
            )));
        }
        let object = obj.cast::<MainFactoryObject>();
        // SAFETY: a successful createInstance for `IMainFactory` returns a live object of that
        // interface with one reference owned by us; its vtable has the `ARAVST3.h` layout. The
        // factory record outlives the object (it lives as long as the module, SDK rule); the
        // object is released exactly once.
        unsafe {
            let vtbl = &*(*object).vtbl;
            let record = (vtbl.get_factory)(obj);
            (vtbl.release)(obj);
            Ok(record)
        }
    })?;
    read.map(Some)
}

/// The ARA factory of `module`, read from its main factory class (`None` without one).
pub(crate) fn read_main_factory(
    module: &Vst3Module,
    classes: &[Vst3ClassInfo],
) -> Result<Option<AraFactoryInfo>, PluginError> {
    let Some(record) = main_factory_record(module, classes)? else {
        return Ok(None);
    };
    let name = main_factory_class(classes).map_or_else(String::new, |c| c.name.clone());
    module
        .guarded("ARA factory record", || {
            // SAFETY: the record lives while `module` is loaded; `read_factory` copies it.
            unsafe { ara::read_factory(record) }
        })?
        .map(Some)
        .map_err(|e| PluginError::LoadFailed(format!("{name}: {e}")))
}
