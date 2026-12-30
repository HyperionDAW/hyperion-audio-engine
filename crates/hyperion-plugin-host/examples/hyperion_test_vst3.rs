//! VST3 test plugins for the plugin-host integration tests: one module with an `IPluginFactory3`
//! exporting every fixture class (see `common/vst3_fixture.rs`). Built as a `cdylib` by
//! `cargo test -p hyperion-plugin-host`; never shipped.
#![allow(
    clippy::cast_possible_truncation,
    clippy::unnecessary_cast,
    reason = "test fixture: VST3 sizes and enum constants are small"
)]

#[path = "common/vst3_fixture.rs"]
mod fixture;

use std::ffi::c_void;
use std::sync::Mutex;

use fixture::{CLASSES, VENDOR, copy_cstring, copy_wstring, fault_at};
use vst3::Steinberg::{
    FIDString, FUnknown, IPluginFactory, IPluginFactory2Trait, IPluginFactory3,
    IPluginFactory3Trait, IPluginFactoryTrait, PClassInfo, PClassInfo_::ClassCardinality_,
    PClassInfo2, PClassInfoW, PFactoryInfo, PFactoryInfo_::FactoryFlags_, int32, kInvalidArgument,
    kResultFalse, kResultOk, tresult,
};
use vst3::{Class, ComPtr, ComRef, ComWrapper};

/// SDK version reported for every class.
const SDK_VERSION: &str = "VST 3.8.0";
/// Version of every class.
const VERSION: &str = "1.0.0";
/// Environment variable that makes `countClasses` crash, hang or report no class
/// (`crash` | `hang` | `empty`); set only for scanner worker processes in tests. With rules
/// (`crash:<file stem>;hang:<file stem>;...`) only the module the worker was asked to scan
/// under that file name misbehaves, so one batch can mix good and bad copies.
const SCAN_MISBEHAVIOUR: &str = "HYPERION_TEST_VST3_SCAN";

/// What this scan should do wrong, if anything.
fn scan_misbehaviour() -> Option<String> {
    let value = std::env::var(SCAN_MISBEHAVIOUR).ok()?;
    if !value.contains(':') {
        return Some(value);
    }
    let scanned = std::env::args().find_map(|a| a.strip_prefix("--plugin=").map(str::to_owned))?;
    let stem = std::path::Path::new(&scanned)
        .file_stem()?
        .to_string_lossy()
        .into_owned();
    value.split(';').find_map(|rule| {
        let (what, name) = rule.split_once(':')?;
        (name == stem).then(|| what.to_owned())
    })
}

/// The fixture factory.
struct Factory {
    context: Mutex<Option<ComPtr<FUnknown>>>,
}

impl Class for Factory {
    type Interfaces = (IPluginFactory3,);
}

impl Drop for Factory {
    fn drop(&mut self) {
        // The last factory reference is released.
        fault_at("release");
    }
}

/// Writes `text` to descriptor 1 of the C runtime, as C/C++ plug-in code calling `printf` does.
#[cfg(windows)]
fn print_to_c_stdout(text: &[u8]) {
    unsafe extern "C" {
        fn _write(fd: i32, buffer: *const c_void, count: u32) -> i32;
    }
    // SAFETY: `text` is valid for `text.len()` bytes; descriptor 1 is the runtime's stdout.
    unsafe {
        _write(
            1,
            text.as_ptr().cast(),
            u32::try_from(text.len()).unwrap_or(0),
        );
    }
}

/// Writes `text` to descriptor 1, as C/C++ plug-in code calling `printf` does (POSIX `write`).
#[cfg(not(windows))]
fn print_to_c_stdout(text: &[u8]) {
    unsafe extern "C" {
        fn write(fd: i32, buffer: *const c_void, count: usize) -> isize;
    }
    // SAFETY: `text` is valid for `text.len()` bytes; descriptor 1 is the process's stdout.
    unsafe {
        write(1, text.as_ptr().cast(), text.len());
    }
}

fn entry(index: int32) -> Option<&'static fixture::ClassEntry> {
    usize::try_from(index).ok().and_then(|i| CLASSES.get(i))
}

impl IPluginFactoryTrait for Factory {
    unsafe fn getFactoryInfo(&self, info: *mut PFactoryInfo) -> tresult {
        if info.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: valid out-pointer from the host.
        let info = unsafe { &mut *info };
        copy_cstring(VENDOR, &mut info.vendor);
        copy_cstring("https://example.invalid/hyperion", &mut info.url);
        copy_cstring("test@example.invalid", &mut info.email);
        info.flags = FactoryFlags_::kUnicode as int32;
        kResultOk
    }

    unsafe fn countClasses(&self) -> int32 {
        // Scanner tests make the module misbehave in the worker process only.
        match scan_misbehaviour().as_deref() {
            Some("crash") => {
                fixture::crash();
                0
            }
            Some("hang") => {
                // Scanner tests: where the hanging worker can be found.
                if let Some(file) = std::env::var_os("HYPERION_TEST_VST3_PID_FILE") {
                    let _ = std::fs::write(file, std::process::id().to_string());
                }
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                }
            }
            Some("empty") => 0,
            // Sandbox tests: a plug-in that prints on the C runtime's standard output while it
            // lists its classes (some shell plug-ins do), which must not reach the host.
            Some("print-stdout") => {
                print_to_c_stdout(
                    b"plug-in chatter on stdout
",
                );
                CLASSES.len() as int32
            }
            // Scanner tests: a plug-in that takes a few seconds to list its classes.
            Some("slow") => {
                std::thread::sleep(std::time::Duration::from_millis(2500));
                CLASSES.len() as int32
            }
            _ => CLASSES.len() as int32,
        }
    }

    unsafe fn getClassInfo(&self, index: int32, info: *mut PClassInfo) -> tresult {
        let Some(class) = entry(index) else {
            return kInvalidArgument;
        };
        if info.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: valid out-pointer from the host.
        let info = unsafe { &mut *info };
        info.cid = class.cid;
        info.cardinality = ClassCardinality_::kManyInstances as int32;
        copy_cstring(class.category, &mut info.category);
        copy_cstring(class.name, &mut info.name);
        kResultOk
    }

    unsafe fn createInstance(
        &self,
        cid: FIDString,
        iid: FIDString,
        obj: *mut *mut c_void,
    ) -> tresult {
        // Scanner tests: a plug-in that crashes only when a class is made (a metadata-only
        // probe of its factory works).
        match scan_misbehaviour().as_deref() {
            Some("crash-instance") => fixture::crash(),
            // Sandbox tests: a plug-in slow to make its classes (a cold first load).
            Some("slow-instance") => std::thread::sleep(std::time::Duration::from_millis(4000)),
            // Scanner tests: a plug-in that refuses to make its classes (a licence or content
            // check that fails), or refuses only the first time (a cold first load): the first
            // worker leaves the file named by HYPERION_TEST_VST3_ONCE_FILE behind.
            Some("refuse-instance") => return kResultFalse,
            Some("refuse-instance-once") => {
                // Decided once per process: the first worker refuses every class.
                static REFUSING: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                let refusing = *REFUSING.get_or_init(|| {
                    let once = std::env::var_os("HYPERION_TEST_VST3_ONCE_FILE");
                    let first = once.filter(|f| !std::path::Path::new(f).exists());
                    first.is_some_and(|once| {
                        let _ = std::fs::write(once, b"refused");
                        // A slow refusal (content loading): a quick one is not retried.
                        std::thread::sleep(std::time::Duration::from_millis(2500));
                        true
                    })
                });
                if refusing {
                    return kResultFalse;
                }
            }
            _ => {}
        }
        let all: Vec<_> = CLASSES.iter().map(|c| c.cid).collect();
        // SAFETY: forwarded host arguments.
        unsafe { fixture::create_instance(cid, iid, obj, &all) }
    }
}

impl IPluginFactory2Trait for Factory {
    unsafe fn getClassInfo2(&self, index: int32, info: *mut PClassInfo2) -> tresult {
        let Some(class) = entry(index) else {
            return kInvalidArgument;
        };
        if info.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: valid out-pointer from the host.
        let info = unsafe { &mut *info };
        info.cid = class.cid;
        info.cardinality = ClassCardinality_::kManyInstances as int32;
        copy_cstring(class.category, &mut info.category);
        copy_cstring(class.name, &mut info.name);
        info.classFlags = 0;
        copy_cstring(class.sub_categories, &mut info.subCategories);
        copy_cstring(VENDOR, &mut info.vendor);
        copy_cstring(VERSION, &mut info.version);
        copy_cstring(SDK_VERSION, &mut info.sdkVersion);
        kResultOk
    }
}

impl IPluginFactory3Trait for Factory {
    unsafe fn getClassInfoUnicode(&self, index: int32, info: *mut PClassInfoW) -> tresult {
        let Some(class) = entry(index) else {
            return kInvalidArgument;
        };
        if info.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: valid out-pointer from the host.
        let info = unsafe { &mut *info };
        info.cid = class.cid;
        info.cardinality = ClassCardinality_::kManyInstances as int32;
        copy_cstring(class.category, &mut info.category);
        copy_wstring(class.name, &mut info.name);
        info.classFlags = 0;
        copy_cstring(class.sub_categories, &mut info.subCategories);
        copy_wstring(VENDOR, &mut info.vendor);
        copy_wstring(VERSION, &mut info.version);
        copy_wstring(SDK_VERSION, &mut info.sdkVersion);
        kResultOk
    }

    unsafe fn setHostContext(&self, context: *mut FUnknown) -> tresult {
        // SAFETY: the host passes its context or null.
        let context = unsafe { ComRef::from_raw(context) }.map(|c| c.to_com_ptr());
        *self
            .context
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = context;
        kResultOk
    }
}

/// The system loader's entry: with `HYPERION_TEST_VST3_ATTACH_SLEEP_MS` set it sleeps that long
/// when the library is mapped (a large plug-in whose loader and initialisers take seconds; a
/// test checks that the main thread does not wait for them).
#[cfg(target_os = "windows")]
#[unsafe(no_mangle)]
extern "system" fn DllMain(
    _module: *mut core::ffi::c_void,
    reason: u32,
    _reserved: *mut core::ffi::c_void,
) -> i32 {
    /// `DLL_PROCESS_ATTACH`.
    const PROCESS_ATTACH: u32 = 1;
    if reason == PROCESS_ATTACH
        && let Some(ms) = std::env::var("HYPERION_TEST_VST3_ATTACH_SLEEP_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
    {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
    1
}

/// Windows module entry.
#[cfg(target_os = "windows")]
#[unsafe(no_mangle)]
extern "system" fn InitDll() -> bool {
    fault_at("init");
    // Sandbox open tests: one line per call (how often the module was initialised), and a slow
    // init (a loader that sits in its own entry code).
    if let Some(log) = std::env::var_os("HYPERION_TEST_VST3_INIT_LOG") {
        use std::io::Write as _;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
        {
            let _ = writeln!(file, "init");
        }
    }
    // Sandbox tests: which process opened the module (a background open nobody takes).
    if let Some(file) = std::env::var_os("HYPERION_TEST_VST3_OPEN_PID_FILE") {
        let _ = std::fs::write(file, std::process::id().to_string());
    }
    if let Some(ms) = std::env::var("HYPERION_TEST_VST3_INIT_SLEEP_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
    fixture::wait_while_cold("HYPERION_TEST_VST3_COLD_FILE");
    true
}

/// Windows module exit.
#[cfg(target_os = "windows")]
#[unsafe(no_mangle)]
extern "system" fn ExitDll() -> bool {
    fault_at("exit");
    // Scanner tests: a module that dies in its exit routine, and one that never comes back
    // from it.
    if scan_misbehaviour().as_deref() == Some("crash-exit") {
        std::process::abort();
    }
    // One that takes a while and then leaves a mark where the test asked for it.
    if scan_misbehaviour().as_deref() == Some("slow-exit") {
        std::thread::sleep(std::time::Duration::from_millis(1500));
        if let Some(mark) = std::env::var_os("HYPERION_TEST_VST3_EXIT_MARK") {
            let _ = std::fs::write(mark, "left");
        }
    }
    if scan_misbehaviour().as_deref() == Some("hang-exit") {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
    true
}

/// Linux module entry.
#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "system" fn ModuleEntry(_handle: *mut c_void) -> bool {
    true
}

/// Linux module exit.
#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "system" fn ModuleExit() -> bool {
    true
}

/// macOS bundle entry.
#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
extern "system" fn bundleEntry(_bundle: *mut c_void) -> bool {
    true
}

/// macOS bundle exit.
#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
extern "system" fn bundleExit() -> bool {
    true
}

/// The module's factory (a new reference per call).
#[unsafe(no_mangle)]
extern "system" fn GetPluginFactory() -> *mut IPluginFactory {
    fault_at("factory");
    ComWrapper::new(Factory {
        context: Mutex::new(None),
    })
    .to_com_ptr::<IPluginFactory>()
    .map_or(core::ptr::null_mut(), ComPtr::into_raw)
}
