//! VST3 test module that offers ARA 2: the gain fixture class plus an ARA main factory class
//! whose `IMainFactory` returns a fixed `ARAFactory` record.
//!
//! The record layout and ids are written here from the public ARA SDK headers (`ARAInterface.h`,
//! `ARAVST3.h`), independently of the host's own copy, so the host test checks its reading
//! against a second, separate reading of the SDK.

#![allow(
    clippy::cast_possible_truncation,
    clippy::unnecessary_cast,
    reason = "test fixture: VST3 sizes and enum constants are small"
)]

#[allow(dead_code, reason = "this module exports only the gain fixture")]
#[macro_use]
#[path = "common/vst3_fixture.rs"]
mod fixture;

#[path = "common/ara_fixture.rs"]
mod ara;

use std::ffi::{c_char, c_void};

use ara::{
    AraFactory, Binding, ExtensionInstance, Ref, Shared, bind_instance, create_document_controller,
    initialize_ara, uninitialize_ara,
};

use fixture::{AUDIO_MODULE_CLASS, GAIN_CID, copy_cstring, sleep_from_env};
use vst3::Steinberg::{
    FIDString, FUnknown, FUnknownVtbl, IPluginFactory, IPluginFactoryTrait, PClassInfo,
    PClassInfo_::ClassCardinality_, PFactoryInfo, TUID, int32, kInvalidArgument, kNoInterface,
    kResultOk, tresult,
};
use vst3::{Class, ComPtr, ComWrapper};

/// Class id of the ARA main factory class (any id unique in this module).
const ARA_CID: TUID = vst3::uid(0x4859_5045, 0x5249_4F4E, 0x4152_4146, 0x4143_5452);

/// `kARAMainFactoryClass`.
const ARA_MAIN_FACTORY_CLASS: &str = "ARA Main Factory Class";

/// `ARA::IMainFactory` interface id.
const MAIN_FACTORY_IID: TUID = vst3::uid(0xDB2A_1669, 0xFAFD_42A5, 0xA82F_864F, 0x7B68_72EA);

static COMPATIBLE: Shared<[*const c_char; 1]> =
    Shared([c"org.hyperion.test.ara.archive.1".as_ptr()]);

/// Notes and tempo entries (`kARAContentTypeNotes`, `kARAContentTypeTempoEntries`).
static CONTENT: [i32; 2] = [10, 20];

static ARA_FACTORY: Shared<AraFactory> = Shared(AraFactory {
    struct_size: size_of::<AraFactory>(),
    lowest_supported_api_generation: 4,  // 2.0 final
    highest_supported_api_generation: 6, // 2.3 final
    factory_id: c"org.hyperion.test.ara".as_ptr(),
    initialize_ara_with_configuration: Some(initialize_ara),
    uninitialize_ara: Some(uninitialize_ara),
    plug_in_name: c"HyperION Test ARA".as_ptr(),
    manufacturer_name: c"HyperION Test".as_ptr(),
    information_url: c"https://example.invalid/ara".as_ptr(),
    version: c"1.0.0".as_ptr(),
    create_document_controller_with_document: Some(create_document_controller),
    document_archive_id: c"org.hyperion.test.ara.archive.2".as_ptr(),
    compatible_document_archive_ids_count: 1,
    compatible_document_archive_ids: COMPATIBLE.0.as_ptr(),
    analyzeable_content_types_count: 2,
    analyzeable_content_types: CONTENT.as_ptr(),
    // Time stretch (1 << 0) that follows the tempo (1 << 1).
    supported_playback_transformation_flags: 0b11,
    supports_storing_audio_file_chunks: 0,
});

// ---------------------------------------------------------------------------------------------
// Plug-in instance binding (`ARAVST3.h` `IPlugInEntryPoint2`): the gain class bound to a
// document logs every renderer and view call into the document's log (see `ara_fixture`).
// ---------------------------------------------------------------------------------------------

/// `ARA::IPlugInEntryPoint2`.
const ENTRY_POINT2_IID: TUID = vst3::uid(0xCD9A_5913, 0xC9EB_46D7, 0x96CA_53AD, 0xD1DB_89F5);

const fn guid(t: TUID) -> vst3::com_scrape_types::Guid {
    let mut g = [0u8; 16];
    let mut i = 0;
    while i < 16 {
        g[i] = t[i] as u8;
        i += 1;
    }
    g
}

/// `IPlugInEntryPoint2`, written by hand (the vst3 crate has no ARA interfaces).
#[repr(C)]
struct IAraEntryPoint2 {
    vtbl: *const IAraEntryPoint2Vtbl,
}

#[repr(C)]
struct IAraEntryPoint2Vtbl {
    base: FUnknownVtbl,
    bind:
        unsafe extern "system" fn(*mut IAraEntryPoint2, Ref, i32, i32) -> *const ExtensionInstance,
}

trait IAraEntryPoint2Trait {
    fn bind(&self, controller: Ref, known: i32, assigned: i32) -> *const ExtensionInstance;
}

impl vst3::com_scrape_types::Unknown for IAraEntryPoint2 {
    unsafe fn query_interface(
        this: *mut Self,
        iid: &vst3::com_scrape_types::Guid,
    ) -> Option<*mut c_void> {
        // SAFETY: the interface starts with the `FUnknown` vtable.
        unsafe { FUnknown::query_interface(this.cast(), iid) }
    }
    unsafe fn add_ref(this: *mut Self) -> usize {
        // SAFETY: as above.
        unsafe { FUnknown::add_ref(this.cast()) }
    }
    unsafe fn release(this: *mut Self) -> usize {
        // SAFETY: as above.
        unsafe { FUnknown::release(this.cast()) }
    }
}

// SAFETY: the vtable starts with `FUnknownVtbl`; the id is the SDK's.
unsafe impl vst3::Interface for IAraEntryPoint2 {
    type Vtbl = IAraEntryPoint2Vtbl;
    const IID: vst3::com_scrape_types::Guid = guid(ENTRY_POINT2_IID);
    fn inherits(iid: &vst3::com_scrape_types::Guid) -> bool {
        iid == &Self::IID || FUnknown::inherits(iid)
    }
}

// SAFETY: as above.
unsafe impl vst3::com_scrape_types::Inherits<FUnknown> for IAraEntryPoint2 {}

impl IAraEntryPoint2 {
    const fn make_vtbl<C, W, const OFFSET: isize>() -> IAraEntryPoint2Vtbl
    where
        C: IAraEntryPoint2Trait + Class,
        W: vst3::com_scrape_types::Wrapper<C>,
    {
        unsafe extern "system" fn bind<C, W, const OFFSET: isize>(
            this: *mut IAraEntryPoint2,
            controller: Ref,
            known: i32,
            assigned: i32,
        ) -> *const ExtensionInstance
        where
            C: IAraEntryPoint2Trait + Class,
            W: vst3::com_scrape_types::Wrapper<C>,
        {
            // SAFETY: `this` is this interface inside the wrapper header at `OFFSET`.
            unsafe {
                let header = this
                    .cast::<u8>()
                    .offset(-OFFSET)
                    .cast::<vst3::com_scrape_types::Header<C>>();
                (*W::data_from_header(header)).bind(controller, known, assigned)
            }
        }
        IAraEntryPoint2Vtbl {
            base: FUnknown::make_vtbl::<C, W, OFFSET>(),
            bind: bind::<C, W, OFFSET>,
        }
    }
}

// SAFETY: `OBJ` points at the vtable made for `C` and `W` at `OFFSET`.
unsafe impl<C, W, const OFFSET: isize> vst3::com_scrape_types::Construct<C, W, OFFSET>
    for IAraEntryPoint2
where
    C: IAraEntryPoint2Trait + Class,
    W: vst3::com_scrape_types::Wrapper<C>,
{
    const OBJ: Self = Self {
        vtbl: &Self::make_vtbl::<C, W, OFFSET>(),
    };
}

/// The gain fixture with `IPlugInEntryPoint2`; its bindings live as long as it does.
#[allow(
    clippy::vec_box,
    reason = "each binding's address is the ref the host holds: it must not move"
)]
struct AraGain(fixture::Core, std::sync::Mutex<Vec<Box<Binding>>>);

impl Class for AraGain {
    type Interfaces = (
        vst3::Steinberg::Vst::IComponent,
        vst3::Steinberg::Vst::IAudioProcessor,
        vst3::Steinberg::Vst::IEditController,
        IAraEntryPoint2,
    );
}
impl_component!(AraGain);
impl_controller!(AraGain);

impl IAraEntryPoint2Trait for AraGain {
    fn bind(&self, controller: Ref, known: i32, assigned: i32) -> *const ExtensionInstance {
        let Some(b) = bind_instance(controller, known, assigned) else {
            return std::ptr::null();
        };
        let out = b.instance();
        self.1
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(b);
        out
    }
}

/// Creates the ARA gain class for `iid`.
///
/// # Safety
/// `iid` must point at 16 bytes and `obj` must be a valid out-pointer.
unsafe fn create_ara_gain(iid: FIDString, obj: *mut *mut c_void) -> tresult {
    let Some(unknown) = ComWrapper::new(AraGain(
        fixture::Core::new(fixture::Kind::Gain, false),
        std::sync::Mutex::new(Vec::new()),
    ))
    .to_com_ptr::<FUnknown>() else {
        return kInvalidArgument;
    };
    let ptr = unknown.as_ptr();
    // SAFETY: `ptr` is a live object; `queryInterface` adds the reference it returns.
    unsafe { ((*(*ptr).vtbl).queryInterface)(ptr, iid.cast::<TUID>(), obj) }
}

/// `IMainFactory` vtable: `queryInterface`, `addRef`, `release`, `getFactory`.
#[repr(C)]
struct MainFactoryVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const TUID, *mut *mut c_void) -> tresult,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_factory: unsafe extern "system" fn(*mut c_void) -> *const AraFactory,
}

#[repr(C)]
struct MainFactoryObject {
    vtbl: &'static MainFactoryVtbl,
}

unsafe extern "system" fn query_interface(
    _this: *mut c_void,
    _iid: *const TUID,
    obj: *mut *mut c_void,
) -> tresult {
    if !obj.is_null() {
        // SAFETY: valid out-pointer from the caller.
        unsafe { *obj = std::ptr::null_mut() };
    }
    kNoInterface
}

/// The object is a static: reference counting is a no-op.
unsafe extern "system" fn add_ref(_this: *mut c_void) -> u32 {
    1
}

unsafe extern "system" fn release(_this: *mut c_void) -> u32 {
    1
}

unsafe extern "system" fn get_factory(_this: *mut c_void) -> *const AraFactory {
    &raw const ARA_FACTORY.0
}

static VTBL: MainFactoryVtbl = MainFactoryVtbl {
    query_interface,
    add_ref,
    release,
    get_factory,
};

static MAIN_FACTORY: MainFactoryObject = MainFactoryObject { vtbl: &VTBL };

struct Factory;

impl Class for Factory {
    type Interfaces = (IPluginFactory,);
}

/// 16 bytes of an id passed by the host.
///
/// # Safety
/// `id` must point at 16 readable bytes.
unsafe fn same_id(id: FIDString, want: &TUID) -> bool {
    // SAFETY: the caller guarantees 16 readable bytes.
    !id.is_null() && unsafe { std::slice::from_raw_parts(id, 16) } == want.as_slice()
}

impl IPluginFactoryTrait for Factory {
    unsafe fn getFactoryInfo(&self, info: *mut PFactoryInfo) -> tresult {
        if info.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: valid out-pointer from the host.
        let info = unsafe { &mut *info };
        copy_cstring("HyperION Test", &mut info.vendor);
        copy_cstring("", &mut info.url);
        copy_cstring("", &mut info.email);
        info.flags = 0;
        kResultOk
    }

    unsafe fn countClasses(&self) -> int32 {
        2
    }

    unsafe fn getClassInfo(&self, index: int32, info: *mut PClassInfo) -> tresult {
        if info.is_null() {
            return kInvalidArgument;
        }
        let (cid, category, name) = match index {
            0 => (GAIN_CID, AUDIO_MODULE_CLASS, "HyperION Test Gain ARA"),
            1 => (ARA_CID, ARA_MAIN_FACTORY_CLASS, "HyperION Test ARA Factory"),
            _ => return kInvalidArgument,
        };
        // SAFETY: valid out-pointer from the host.
        let info = unsafe { &mut *info };
        info.cid = cid;
        info.cardinality = ClassCardinality_::kManyInstances as int32;
        copy_cstring(category, &mut info.category);
        copy_cstring(name, &mut info.name);
        kResultOk
    }

    unsafe fn createInstance(
        &self,
        cid: FIDString,
        iid: FIDString,
        obj: *mut *mut c_void,
    ) -> tresult {
        // SAFETY: the host passes 16-byte ids.
        if unsafe { same_id(cid, &ARA_CID) } {
            if obj.is_null() {
                return kInvalidArgument;
            }
            // SAFETY: as above; `obj` is a valid out-pointer.
            if unsafe { same_id(iid, &MAIN_FACTORY_IID) } {
                // SAFETY: `obj` is a valid out-pointer (checked above); the object is a static.
                unsafe { *obj = (&raw const MAIN_FACTORY).cast_mut().cast() };
                return kResultOk;
            }
            // SAFETY: valid out-pointer.
            unsafe { *obj = std::ptr::null_mut() };
            return kNoInterface;
        }
        // SAFETY: the host passes 16-byte ids.
        if unsafe { same_id(cid, &GAIN_CID) } {
            if iid.is_null() || obj.is_null() {
                return kInvalidArgument;
            }
            // SAFETY: checked ids and out-pointer.
            return unsafe { create_ara_gain(iid, obj) };
        }
        // SAFETY: forwarded host arguments.
        unsafe { fixture::create_instance(cid, iid, obj, &[GAIN_CID]) }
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
