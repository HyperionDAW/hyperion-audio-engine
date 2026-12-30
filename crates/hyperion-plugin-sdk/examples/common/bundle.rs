//! Reads the classes of a built VST3 module for its `moduleinfo.json`. Works for any VST3 module,
//! not only for one made with this SDK.
//!
//! FFI: loads the module with `libloading`, calls its `GetPluginFactory` and reads class info
//! through the factory interfaces; every pointer comes from the module and is used while the
//! library stays loaded.

use std::path::Path;

use hyperion_plugin_sdk::module_info::{ClassRecord, ModuleRecord, cid_hex};
use vst3::ComPtr;
use vst3::Steinberg::{
    IPluginFactory, IPluginFactory2, IPluginFactory2Trait, IPluginFactory3, IPluginFactory3Trait,
    IPluginFactoryTrait, PClassInfo, PClassInfo2, PClassInfoW, PFactoryInfo, kResultOk,
};

fn cstr(text: &[std::ffi::c_char]) -> String {
    let bytes: Vec<u8> = text
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn wstr(text: &[u16]) -> String {
    let units: Vec<u16> = text.iter().take_while(|&&c| c != 0).copied().collect();
    String::from_utf16_lossy(&units)
}

/// The module record of the library at `lib`, read from its factory.
///
/// # Errors
/// The library or its factory cannot be loaded.
pub fn read_module(lib: &Path, name: &str, version: &str) -> Result<ModuleRecord, String> {
    // SAFETY: loading runs the module's initialisers; the caller chose to trust it (our own
    // build output). The library stays loaded until the function returns, after every factory
    // reference is dropped.
    let library = unsafe { libloading::Library::new(lib) }.map_err(|e| e.to_string())?;
    #[cfg(windows)]
    {
        // SAFETY: `InitDll` takes no arguments and returns a bool (VST3 module contract).
        if let Ok(init) = unsafe { library.get::<extern "system" fn() -> bool>(b"InitDll") } {
            init();
        }
    }
    // SAFETY: the VST3 entry point signature.
    let entry =
        unsafe { library.get::<extern "system" fn() -> *mut IPluginFactory>(b"GetPluginFactory") }
            .map_err(|e| e.to_string())?;
    // SAFETY: `GetPluginFactory` returns a factory with one reference for the caller, which the
    // `ComPtr` adopts.
    let factory = unsafe { ComPtr::from_raw(entry()) }.ok_or("no factory")?;
    let mut module = ModuleRecord {
        name: name.to_owned(),
        version: version.to_owned(),
        ..ModuleRecord::default()
    };
    // SAFETY: plain factory calls with valid out-pointers (zeroed plain-data structs).
    unsafe {
        let mut info: PFactoryInfo = std::mem::zeroed();
        if factory.getFactoryInfo(&raw mut info) == kResultOk {
            module.vendor = cstr(&info.vendor);
            module.url = cstr(&info.url);
            module.email = cstr(&info.email);
            module.factory_flags = info.flags;
        }
        let f2 = factory.cast::<IPluginFactory2>();
        let f3 = factory.cast::<IPluginFactory3>();
        for i in 0..factory.countClasses() {
            let mut basic: PClassInfo = std::mem::zeroed();
            if factory.getClassInfo(i, &raw mut basic) != kResultOk {
                continue;
            }
            let mut record = ClassRecord {
                cid: cid_hex(&basic.cid.map(|b| b as u8)),
                category: cstr(&basic.category),
                name: cstr(&basic.name),
                vendor: module.vendor.clone(),
                version: String::new(),
                sdk_version: String::new(),
                sub_categories: String::new(),
                class_flags: 0,
                cardinality: basic.cardinality,
            };
            let mut w: PClassInfoW = std::mem::zeroed();
            let mut c2: PClassInfo2 = std::mem::zeroed();
            if let Some(f3) = &f3
                && f3.getClassInfoUnicode(i, &raw mut w) == kResultOk
            {
                record.name = wstr(&w.name);
                record.vendor = wstr(&w.vendor);
                record.version = wstr(&w.version);
                record.sdk_version = wstr(&w.sdkVersion);
                record.sub_categories = cstr(&w.subCategories);
                record.class_flags = w.classFlags;
            } else if let Some(f2) = &f2
                && f2.getClassInfo2(i, &raw mut c2) == kResultOk
            {
                record.vendor = cstr(&c2.vendor);
                record.version = cstr(&c2.version);
                record.sdk_version = cstr(&c2.sdkVersion);
                record.sub_categories = cstr(&c2.subCategories);
                record.class_flags = c2.classFlags;
            }
            module.classes.push(record);
        }
    }
    drop(factory);
    Ok(module)
}
