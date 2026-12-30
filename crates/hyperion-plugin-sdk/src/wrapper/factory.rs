//! The module's `IPluginFactory3`: two classes (component, controller) per exported plug-in.

use std::ffi::c_void;
use std::sync::Mutex;

use vst3::Steinberg::{
    FIDString, FUnknown, IPluginFactory, IPluginFactory2Trait, IPluginFactory3,
    IPluginFactory3Trait, IPluginFactoryTrait, PClassInfo, PClassInfo_::ClassCardinality_,
    PClassInfo2, PClassInfoW, PFactoryInfo, PFactoryInfo_::FactoryFlags_, TUID, int32,
    kInvalidArgument, kResultOk, tresult,
};
use vst3::{Class, ComPtr, ComRef, ComWrapper};

use super::{ClassEntry, SDK_VERSION, copy_cstring, copy_wstring, swap, tuid};
use crate::PluginInfo;

const COMPONENT: &str = "Audio Module Class";
const CONTROLLER: &str = "Component Controller Class";

struct Factory {
    /// The available classes with their descriptions, read once when the factory is made.
    classes: Vec<(ClassEntry, PluginInfo)>,
    context: Mutex<Option<ComPtr<FUnknown>>>,
}

impl Class for Factory {
    type Interfaces = (IPluginFactory3,);
}

/// One factory class: the plug-in and whether it is the controller half.
fn class(classes: &[(ClassEntry, PluginInfo)], index: int32) -> Option<(PluginInfo, bool)> {
    let index = usize::try_from(index).ok()?;
    let (_, info) = classes.get(index / 2)?;
    Some((*info, index % 2 == 1))
}

fn describe(info: &PluginInfo, controller: bool) -> (TUID, &'static str, String) {
    if controller {
        (tuid(&info.controller_class_id()), CONTROLLER, String::new())
    } else {
        (tuid(&info.class_id), COMPONENT, info.vst3_sub_categories())
    }
}

impl IPluginFactoryTrait for Factory {
    unsafe fn getFactoryInfo(&self, info: *mut PFactoryInfo) -> tresult {
        if info.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: a non-null out-pointer from the host, valid for the call.
        let info = unsafe { &mut *info };
        let first = self.classes.first().map(|c| c.1);
        copy_cstring(first.map_or("", |i| i.vendor), &mut info.vendor);
        copy_cstring(first.map_or("", |i| i.url), &mut info.url);
        copy_cstring(first.map_or("", |i| i.email), &mut info.email);
        info.flags = FactoryFlags_::kUnicode as int32;
        kResultOk
    }

    unsafe fn countClasses(&self) -> int32 {
        (self.classes.len() * 2) as int32
    }

    unsafe fn getClassInfo(&self, index: int32, info: *mut PClassInfo) -> tresult {
        let Some((plugin, controller)) = class(&self.classes, index) else {
            return kInvalidArgument;
        };
        if info.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: a non-null out-pointer from the host, valid for the call.
        let info = unsafe { &mut *info };
        let (cid, category, _) = describe(&plugin, controller);
        info.cid = cid;
        info.cardinality = ClassCardinality_::kManyInstances as int32;
        copy_cstring(category, &mut info.category);
        copy_cstring(plugin.name, &mut info.name);
        kResultOk
    }

    unsafe fn createInstance(
        &self,
        cid: FIDString,
        iid: FIDString,
        obj: *mut *mut c_void,
    ) -> tresult {
        if cid.is_null() || iid.is_null() || obj.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: the host passes a 16-byte class id and a writable out-pointer.
        let (cid, out) = unsafe { (*cid.cast::<TUID>(), &mut *obj) };
        *out = std::ptr::null_mut();
        let made = self.classes.iter().find_map(|(entry, info)| {
            if cid == tuid(&info.class_id) {
                Some((entry.create_component)())
            } else if cid == tuid(&info.controller_class_id()) {
                Some((entry.create_controller)())
            } else {
                None
            }
        });
        let Some(made) = made else {
            return kInvalidArgument;
        };
        let Some(instance) = made else {
            // The plug-in's parameter list is invalid.
            return vst3::Steinberg::kResultFalse;
        };
        let ptr = instance.as_ptr();
        // SAFETY: `ptr` is a live object (held by `instance`); `queryInterface` adds the
        // reference the host receives in `obj`, and `instance` drops its own afterwards.
        unsafe { ((*(*ptr).vtbl).queryInterface)(ptr, iid.cast::<TUID>().cast_mut(), obj) }
    }
}

impl IPluginFactory2Trait for Factory {
    unsafe fn getClassInfo2(&self, index: int32, info: *mut PClassInfo2) -> tresult {
        let Some((plugin, controller)) = class(&self.classes, index) else {
            return kInvalidArgument;
        };
        if info.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: a non-null out-pointer from the host, valid for the call.
        let info = unsafe { &mut *info };
        let (cid, category, sub) = describe(&plugin, controller);
        info.cid = cid;
        info.cardinality = ClassCardinality_::kManyInstances as int32;
        copy_cstring(category, &mut info.category);
        copy_cstring(plugin.name, &mut info.name);
        info.classFlags = 0;
        copy_cstring(&sub, &mut info.subCategories);
        copy_cstring(plugin.vendor, &mut info.vendor);
        copy_cstring(plugin.version, &mut info.version);
        copy_cstring(SDK_VERSION, &mut info.sdkVersion);
        kResultOk
    }
}

impl IPluginFactory3Trait for Factory {
    unsafe fn getClassInfoUnicode(&self, index: int32, info: *mut PClassInfoW) -> tresult {
        let Some((plugin, controller)) = class(&self.classes, index) else {
            return kInvalidArgument;
        };
        if info.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: a non-null out-pointer from the host, valid for the call.
        let info = unsafe { &mut *info };
        let (cid, category, sub) = describe(&plugin, controller);
        info.cid = cid;
        info.cardinality = ClassCardinality_::kManyInstances as int32;
        copy_cstring(category, &mut info.category);
        copy_wstring(plugin.name, &mut info.name);
        info.classFlags = 0;
        copy_cstring(&sub, &mut info.subCategories);
        copy_wstring(plugin.vendor, &mut info.vendor);
        copy_wstring(plugin.version, &mut info.version);
        copy_wstring(SDK_VERSION, &mut info.sdkVersion);
        kResultOk
    }

    unsafe fn setHostContext(&self, context: *mut FUnknown) -> tresult {
        // SAFETY: the host passes its context (valid for the call) or null; `to_com_ptr` adds the
        // reference the factory keeps.
        let context = unsafe { ComRef::from_raw(context) }.map(|c| c.to_com_ptr());
        swap(&self.context, context);
        kResultOk
    }
}

/// The factory of a module's classes, with one reference for the host (`GetPluginFactory`).
/// Classes whose description is not available ([`PluginInfo::is_available`]) are left out.
#[must_use]
pub fn get_plugin_factory(classes: &'static [ClassEntry]) -> *mut c_void {
    let classes = classes
        .iter()
        .map(|entry| (*entry, (entry.info)()))
        .filter(|(_, info)| info.is_available())
        .collect();
    ComWrapper::new(Factory {
        classes,
        context: Mutex::new(None),
    })
    .to_com_ptr::<IPluginFactory>()
    .map_or(std::ptr::null_mut(), |p| p.into_raw().cast())
}
