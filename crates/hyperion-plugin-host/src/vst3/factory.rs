//! Factory enumeration (`IPluginFactory`, `IPluginFactory2`, `IPluginFactory3`).

use vst3::Steinberg::{
    FUnknown, IPluginFactory, IPluginFactory2, IPluginFactory2Trait, IPluginFactory3,
    IPluginFactory3Trait, IPluginFactoryTrait, PClassInfo, PClassInfo2, PClassInfoW, PFactoryInfo,
    TUID,
};
use vst3::{ComPtr, ComWrapper};

use super::host::HostServices;
use super::util::{char8_to_string, ok, tchar_to_string};
use crate::legacy::catalogue_entry::{vst3_class_uid, vst3_older_uid};
use crate::reported;

/// Class category of audio components.
pub const AUDIO_MODULE_CLASS: &str = "Audio Module Class";
/// Class category of separate edit controllers.
pub const COMPONENT_CONTROLLER_CLASS: &str = "Component Controller Class";

/// Factory-level information.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FactoryInfo {
    /// Vendor.
    pub vendor: String,
    /// Vendor URL.
    pub url: String,
    /// Vendor e-mail.
    pub email: String,
    /// `PFactoryInfo::flags`.
    pub flags: i32,
    /// Highest factory interface version implemented (1, 2 or 3).
    pub interface_version: u8,
}

/// One class exported by a factory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vst3ClassInfo {
    /// Class id (memory order as returned by the factory).
    pub cid: TUID,
    /// Index in the factory.
    pub index: i32,
    /// Class name.
    pub name: String,
    /// Category (`"Audio Module Class"`, ...).
    pub category: String,
    /// Sub-categories joined with `|` (`"Fx|Delay"`); empty for version-1 factories.
    pub sub_categories: String,
    /// Vendor (class vendor, falling back to the factory vendor).
    pub vendor: String,
    /// Version string.
    pub version: String,
    /// SDK version string.
    pub sdk_version: String,
    /// `PClassInfo2::classFlags`.
    pub class_flags: u32,
    /// Cardinality (`kManyInstances`).
    pub cardinality: i32,
}

impl Vst3ClassInfo {
    /// `true` for audio components (instantiable as plugins).
    pub fn is_audio_module(&self) -> bool {
        self.category == AUDIO_MODULE_CLASS
    }

    /// `true` for separate edit-controller classes.
    pub fn is_controller(&self) -> bool {
        self.category == COMPONENT_CONTROLLER_CLASS
    }

    /// `true` when a sub-category says "Instrument" (legacy rule: case-insensitive contains).
    pub fn is_instrument(&self) -> bool {
        self.sub_categories.to_lowercase().contains("instrument")
    }

    /// Class id bytes in memory order.
    pub fn cid_bytes(&self) -> [u8; 16] {
        self.cid.map(|c| u8::from_ne_bytes(c.to_ne_bytes()))
    }

    /// Legacy catalogue `uniqueId` of this class (platform word order).
    pub fn class_uid(&self) -> i32 {
        vst3_class_uid(&self.cid_bytes())
    }

    /// Legacy catalogue `uid` of this class.
    pub fn older_uid(&self) -> i32 {
        vst3_older_uid(&self.cid_bytes())
    }
}

/// Enumerates the classes of `factory`, preferring the richest interface the factory implements.
/// For version 3 factories the host context is set first (as hosts are expected to).
pub(crate) fn enumerate(
    factory: &ComPtr<IPluginFactory>,
    host: &ComWrapper<HostServices>,
) -> (FactoryInfo, Vec<Vst3ClassInfo>) {
    let factory2 = factory.cast::<IPluginFactory2>();
    let factory3 = factory.cast::<IPluginFactory3>();
    if let (Some(f3), Some(host)) = (
        &factory3,
        host.as_com_ref::<vst3::Steinberg::Vst::IHostApplication>(),
    ) {
        // SAFETY: the host context outlives the factory (both owned by the format).
        unsafe {
            f3.setHostContext(host.as_ptr().cast::<FUnknown>());
        }
    }

    // SAFETY: `PFactoryInfo` is plain data; zero is valid.
    let mut info: PFactoryInfo = unsafe { core::mem::zeroed() };
    // SAFETY: valid out-pointer.
    let have_info = ok(unsafe { factory.getFactoryInfo(&raw mut info) });
    let factory_info = FactoryInfo {
        vendor: if have_info {
            char8_to_string(&info.vendor)
        } else {
            String::new()
        },
        url: if have_info {
            char8_to_string(&info.url)
        } else {
            String::new()
        },
        email: if have_info {
            char8_to_string(&info.email)
        } else {
            String::new()
        },
        flags: if have_info { info.flags } else { 0 },
        interface_version: if factory3.is_some() {
            3
        } else if factory2.is_some() {
            2
        } else {
            1
        },
    };

    // SAFETY: plain query.
    let count = unsafe { factory.countClasses() };
    let mut classes = Vec::new();
    for index in 0..reported::count(count, reported::MAX_CLASSES) {
        let class = if let Some(f3) = &factory3 {
            // SAFETY: plain data; zero is valid.
            let mut w: PClassInfoW = unsafe { core::mem::zeroed() };
            // SAFETY: valid out-pointer.
            ok(unsafe { f3.getClassInfoUnicode(index, &raw mut w) }).then(|| Vst3ClassInfo {
                cid: w.cid,
                index,
                name: tchar_to_string(&w.name),
                category: char8_to_string(&w.category),
                sub_categories: char8_to_string(&w.subCategories),
                vendor: tchar_to_string(&w.vendor),
                version: tchar_to_string(&w.version),
                sdk_version: tchar_to_string(&w.sdkVersion),
                class_flags: w.classFlags,
                cardinality: w.cardinality,
            })
        } else {
            None
        };
        let class = class.or_else(|| {
            let f2 = factory2.as_ref()?;
            // SAFETY: plain data; zero is valid.
            let mut c2: PClassInfo2 = unsafe { core::mem::zeroed() };
            // SAFETY: valid out-pointer.
            ok(unsafe { f2.getClassInfo2(index, &raw mut c2) }).then(|| Vst3ClassInfo {
                cid: c2.cid,
                index,
                name: char8_to_string(&c2.name),
                category: char8_to_string(&c2.category),
                sub_categories: char8_to_string(&c2.subCategories),
                vendor: char8_to_string(&c2.vendor),
                version: char8_to_string(&c2.version),
                sdk_version: char8_to_string(&c2.sdkVersion),
                class_flags: c2.classFlags,
                cardinality: c2.cardinality,
            })
        });
        let class = class.or_else(|| {
            // SAFETY: plain data; zero is valid.
            let mut c1: PClassInfo = unsafe { core::mem::zeroed() };
            // SAFETY: valid out-pointer.
            ok(unsafe { factory.getClassInfo(index, &raw mut c1) }).then(|| Vst3ClassInfo {
                cid: c1.cid,
                index,
                name: char8_to_string(&c1.name),
                category: char8_to_string(&c1.category),
                sub_categories: String::new(),
                vendor: String::new(),
                version: String::new(),
                sdk_version: String::new(),
                class_flags: 0,
                cardinality: c1.cardinality,
            })
        });
        if let Some(mut class) = class {
            if class.vendor.is_empty() {
                class.vendor.clone_from(&factory_info.vendor);
            }
            classes.push(class);
        }
    }
    (factory_info, classes)
}
