//! Loading of VST3 modules: bundle layout (`Name.vst3/Contents/<arch>/Name.vst3`) and the legacy
//! single-file layout (`Name.vst3` is the library itself), entry/exit functions and the factory.

use std::path::{Path, PathBuf};

use vst3::ComPtr;
use vst3::Steinberg::IPluginFactory;

use crate::PluginError;

/// `GetPluginFactory` export.
type GetFactoryFn = unsafe extern "system" fn() -> *mut IPluginFactory;
/// `ExitDll` (Windows) / `ModuleExit` (Linux) / `bundleExit` (macOS).
type ExitFn = unsafe extern "system" fn() -> bool;

/// Name of the platform entry function, for fault messages.
const ENTRY_NAME: &str = if cfg!(target_os = "linux") {
    "ModuleEntry"
} else if cfg!(target_os = "macos") {
    "bundleEntry"
} else {
    "InitDll"
};

/// Calls the platform entry function (`InitDll` / `ModuleEntry`) if exported and returns the
/// matching exit function.
#[cfg(target_os = "windows")]
fn call_entry(library: &libloading::Library) -> Result<Option<ExitFn>, &'static str> {
    // SAFETY: symbol types follow the VST3 module ABI (`bool InitDll()`, `bool ExitDll()`).
    let init = unsafe { library.get::<ExitFn>(b"InitDll\0") }
        .ok()
        .map(|s| *s);
    // SAFETY: as above.
    let exit = unsafe { library.get::<ExitFn>(b"ExitDll\0") }
        .ok()
        .map(|s| *s);
    if let Some(init) = init {
        // SAFETY: `InitDll` takes no arguments and is called once before the factory is used.
        if !unsafe { init() } {
            return Err("InitDll returned false");
        }
    }
    Ok(exit)
}

/// Calls the platform entry function (`InitDll` / `ModuleEntry`) if exported and returns the
/// matching exit function.
#[cfg(target_os = "linux")]
fn call_entry(
    library: &libloading::Library,
    handle: *mut core::ffi::c_void,
) -> Result<Option<ExitFn>, &'static str> {
    type ModuleEntryFn = unsafe extern "system" fn(*mut core::ffi::c_void) -> bool;
    // SAFETY: symbol types follow the VST3 module ABI on Linux.
    let entry = unsafe { library.get::<ModuleEntryFn>(b"ModuleEntry\0") }
        .ok()
        .map(|s| *s);
    // SAFETY: as above.
    let exit = unsafe { library.get::<ExitFn>(b"ModuleExit\0") }
        .ok()
        .map(|s| *s);
    if let Some(entry) = entry {
        // SAFETY: `ModuleEntry` receives the module's `dlopen` handle, valid while the module is
        // loaded; plug-ins find their own bundle (the editor's resources) with it.
        if !unsafe { entry(handle) } {
            return Err("ModuleEntry returned false");
        }
    }
    Ok(exit)
}

/// Calls `bundleEntry` (macOS) with the module's `CFBundleRef` (null for a single-file module)
/// if exported and returns `bundleExit`.
#[cfg(target_os = "macos")]
fn call_entry(
    library: &libloading::Library,
    bundle: Option<&mac::Bundle>,
) -> Result<Option<ExitFn>, &'static str> {
    type BundleEntryFn = unsafe extern "system" fn(*const core::ffi::c_void) -> bool;
    // SAFETY: symbol types follow the VST3 module ABI on macOS (`bool bundleEntry(CFBundleRef)`,
    // `bool bundleExit()`).
    let entry = unsafe { library.get::<BundleEntryFn>(b"bundleEntry\0") }
        .ok()
        .map(|s| *s);
    // SAFETY: as above.
    let exit = unsafe { library.get::<ExitFn>(b"bundleExit\0") }
        .ok()
        .map(|s| *s);
    if let Some(entry) = entry {
        let raw = bundle.map_or(core::ptr::null(), mac::Bundle::raw);
        // SAFETY: `bundleEntry` receives the bundle reference, which stays alive (owned by the
        // module) until after `bundleExit`; the SDK retains it itself as well.
        if !unsafe { entry(raw) } {
            return Err("bundleEntry returned false");
        }
    }
    Ok(exit)
}

/// No VST3 module ABI on other platforms.
#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn call_entry(_library: &libloading::Library) -> Result<Option<ExitFn>, &'static str> {
    Err("VST3 modules are not supported on this platform")
}

/// The `CFBundleRef` of a macOS VST3 bundle (`bundleEntry` takes it).
#[cfg(target_os = "macos")]
mod mac {
    use core::ffi::c_void;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    type CfRef = *const c_void;

    // SAFETY: the declarations match CoreFoundation's C signatures (CFURL.h, CFBundle.h,
    // CFBase.h): every `CF*Ref` and `CFAllocatorRef` is a pointer (`CfRef`), `CFIndex` is
    // `signed long` (`isize` on the 64-bit targets), `Boolean` is `unsigned char` (`u8`),
    // `UInt8 *` is `*const u8`. The framework is linked by the attribute above.
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFURLCreateFromFileSystemRepresentation(
            allocator: CfRef,
            buffer: *const u8,
            length: isize,
            is_directory: u8,
        ) -> CfRef;
        fn CFBundleCreate(allocator: CfRef, url: CfRef) -> CfRef;
        fn CFRelease(object: CfRef);
    }

    /// An owned `CFBundleRef`; released on drop.
    #[derive(Debug)]
    pub(super) struct Bundle(CfRef);

    impl Bundle {
        /// The bundle at the directory `path`, or `None` when CoreFoundation does not take it.
        pub(super) fn create(path: &Path) -> Option<Self> {
            let bytes = path.as_os_str().as_bytes();
            let length = isize::try_from(bytes.len()).ok()?;
            // SAFETY: `bytes` is valid for `length` bytes; a null allocator is the default one.
            let url = unsafe {
                CFURLCreateFromFileSystemRepresentation(
                    core::ptr::null(),
                    bytes.as_ptr(),
                    length,
                    1,
                )
            };
            if url.is_null() {
                return None;
            }
            // SAFETY: `url` is a valid CFURL; the bundle holds its own reference to what it needs.
            let bundle = unsafe { CFBundleCreate(core::ptr::null(), url) };
            // SAFETY: `url` was created above and is released once.
            unsafe { CFRelease(url) };
            (!bundle.is_null()).then_some(Self(bundle))
        }

        pub(super) fn raw(&self) -> CfRef {
            self.0
        }
    }

    impl Drop for Bundle {
        fn drop(&mut self) {
            // SAFETY: the reference was created by `CFBundleCreate` and is released once.
            unsafe { CFRelease(self.0) };
        }
    }

    // SAFETY: CoreFoundation objects are reference counted with atomic counts and a bundle is
    // only read after creation; the module hands it to the plug-in on its main thread.
    unsafe impl Send for Bundle {}
    // SAFETY: as above.
    unsafe impl Sync for Bundle {}
}

/// Architecture folder inside a bundle's `Contents` directory.
#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
const ARCH_DIRS: &[&str] = &["x86_64-win"];
#[cfg(all(target_os = "windows", target_arch = "aarch64"))]
const ARCH_DIRS: &[&str] = &["arm64-win", "arm64x-win", "arm64ec-win"];
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const ARCH_DIRS: &[&str] = &["x86_64-linux"];
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const ARCH_DIRS: &[&str] = &["aarch64-linux"];
/// macOS bundles keep one (universal) library in `Contents/MacOS`.
#[cfg(target_os = "macos")]
const ARCH_DIRS: &[&str] = &["MacOS"];
#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
const ARCH_DIRS: &[&str] = &[];

/// Library file extension inside a bundle (none on macOS: `Contents/MacOS/<name>`).
#[cfg(target_os = "windows")]
const BINARY_EXT: &str = "vst3";
#[cfg(target_os = "macos")]
const BINARY_EXT: &str = "";
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const BINARY_EXT: &str = "so";

/// `true` for a library file name inside a bundle's architecture folder.
fn has_binary_ext(path: &Path) -> bool {
    match path.extension() {
        None => BINARY_EXT.is_empty(),
        Some(e) => !BINARY_EXT.is_empty() && e.eq_ignore_ascii_case(BINARY_EXT),
    }
}

/// A loaded VST3 module. Dropping it releases the factory, calls the exit function and unloads
/// the library, in that order.
pub struct Vst3Module {
    path: PathBuf,
    binary: PathBuf,
    factory: Option<ComPtr<IPluginFactory>>,
    exit: Option<ExitFn>,
    library: Option<libloading::Library>,
    /// Set for modules kept for the session (Windows): when dropped they call their exit function
    /// but stay mapped until the process ends (see [`release_session_modules`]).
    stay_mapped: core::sync::atomic::AtomicBool,
    /// Set once module code faulted (factory calls, see [`Vst3Module::fault`]): the module is
    /// not called again, not even its exit function, and its library stays mapped.
    faulted: core::sync::atomic::AtomicBool,
    /// The bundle reference `bundleEntry` received (macOS); released after the exit function.
    #[cfg(target_os = "macos")]
    bundle: Option<mac::Bundle>,
}

impl core::fmt::Debug for Vst3Module {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Vst3Module")
            .field("path", &self.path)
            .field("binary", &self.binary)
            .finish_non_exhaustive()
    }
}

/// Resolves the library file for a `.vst3` path: a bundle directory (`Contents/<arch>/<stem>.vst3`,
/// falling back to the only library in the arch folder) or the legacy single file.
pub fn resolve_binary(path: &Path) -> Result<PathBuf, PluginError> {
    if path.is_file() {
        return Ok(path.to_path_buf());
    }
    if !path.is_dir() {
        return Err(PluginError::LoadFailed(format!(
            "{} does not exist",
            path.display()
        )));
    }
    let stem = path
        .file_stem()
        .ok_or_else(|| PluginError::LoadFailed(format!("{} has no file name", path.display())))?;
    for arch in ARCH_DIRS {
        let dir = path.join("Contents").join(arch);
        let named = dir.join(stem).with_extension(BINARY_EXT);
        if named.is_file() {
            return Ok(named);
        }
        if let Ok(entries) = std::fs::read_dir(&dir) {
            let mut libs = entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.is_file() && has_binary_ext(p));
            if let (Some(only), None) = (libs.next(), libs.next()) {
                return Ok(only);
            }
        }
    }
    Err(PluginError::LoadFailed(format!(
        "no {} binary for this platform inside bundle {}",
        ARCH_DIRS.join("/"),
        path.display()
    )))
}

impl Vst3Module {
    /// Loads the module at `path` (bundle or single file) and obtains its factory.
    pub fn load(path: &Path) -> Result<Self, PluginError> {
        let binary = resolve_binary(path)?;
        let _inside = crate::crash_marker::inside(crate::PluginFormatKind::Vst3, path, "");
        let fail = |what: &str| PluginError::LoadFailed(format!("{}: {what}", binary.display()));
        // A fault in module code after the library is mapped: the module is in an unknown state,
        // so it is never called again (no exit function) and stays mapped (its threads may run).
        let crashed = |library: libloading::Library, what: &str, fault: crate::shield::Fault| {
            core::mem::forget(library);
            PluginError::Crashed(format!("{}: {fault} in {what}", binary.display()))
        };
        let step = crate::load_timing::step("module LoadLibrary");
        // Not shielded: the system loader runs the library's initialisers under its own lock and
        // handles their exceptions itself (the load fails); catching one here instead would leave
        // that lock held. Only the sandbox contains a library that kills its process on load.
        // SAFETY: loading a plugin library runs its initialisers; this is the documented purpose of
        // hosting.
        let library =
            unsafe { libloading::Library::new(&binary) }.map_err(|e| fail(&e.to_string()))?;
        drop(step);
        // The module's `dlopen` handle, for `ModuleEntry`.
        #[cfg(target_os = "linux")]
        let (library, handle) = {
            use libloading::os::unix;
            let handle = unix::Library::from(library).into_raw();
            // SAFETY: `handle` came out of the library a line above and nothing else owns it.
            let library = unsafe { unix::Library::from_raw(handle) };
            (libloading::Library::from(library), handle)
        };
        // A mapping made ahead on a background thread is not needed any more.
        take_mapped_ahead(&binary);
        // A library may install its own fault handlers when it loads: chain ours (POSIX).
        crate::shield::install();

        let step = crate::load_timing::step("module InitDll");
        #[cfg(target_os = "macos")]
        let bundle = path.is_dir().then(|| mac::Bundle::create(path)).flatten();
        #[cfg(target_os = "macos")]
        let entry_result = shielded(|| call_entry(&library, bundle.as_ref()));
        #[cfg(target_os = "linux")]
        let entry_result = shielded(|| call_entry(&library, handle));
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let entry_result = shielded(|| call_entry(&library));
        let exit = match entry_result {
            Ok(exit) => exit.map_err(fail)?,
            Err(fault) => return Err(crashed(library, ENTRY_NAME, fault)),
        };
        drop(step);
        let step = crate::load_timing::step("module GetPluginFactory");

        // SAFETY: `GetPluginFactory` has the signature `IPluginFactory* PLUGIN_API ()`.
        let get_factory = unsafe { library.get::<GetFactoryFn>(b"GetPluginFactory\0") }
            .map(|symbol| *symbol)
            .map_err(|_| fail("GetPluginFactory not exported"))?;
        // SAFETY: calling the exported factory getter (the library is loaded and its entry
        // function succeeded); it returns an owned reference or null.
        let raw = match shielded(|| unsafe { get_factory() }) {
            Ok(raw) => raw,
            Err(fault) => return Err(crashed(library, "GetPluginFactory", fault)),
        };
        // SAFETY: `GetPluginFactory` returns a new reference (the SDK increments it), so the
        // pointer is adopted without an extra `addRef`.
        let factory = unsafe { ComPtr::from_raw(raw) }.ok_or_else(|| fail("null factory"))?;
        drop(step);

        Ok(Self {
            path: path.to_path_buf(),
            binary,
            factory: Some(factory),
            exit,
            library: Some(library),
            stay_mapped: core::sync::atomic::AtomicBool::new(false),
            faulted: core::sync::atomic::AtomicBool::new(false),
            #[cfg(target_os = "macos")]
            bundle,
        })
    }

    /// Runs `f` (a call into the module's factory) under the crash shield. After a fault the
    /// module is marked faulted: it is not called again and stays loaded.
    pub(crate) fn guarded<R>(&self, what: &str, f: impl FnMut() -> R) -> Result<R, PluginError> {
        if self.is_faulted() {
            return Err(PluginError::Crashed(format!(
                "{}: faulted earlier",
                self.binary.display()
            )));
        }
        shielded(f).map_err(|fault| {
            self.faulted
                .store(true, core::sync::atomic::Ordering::Release);
            PluginError::Crashed(format!("{}: {fault} in {what}", self.binary.display()))
        })
    }

    /// `true` once module code faulted inside [`Vst3Module::guarded`].
    pub fn is_faulted(&self) -> bool {
        self.faulted.load(core::sync::atomic::Ordering::Acquire)
    }

    /// Path the module was loaded from (bundle or file).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The library file actually loaded.
    pub fn binary(&self) -> &Path {
        &self.binary
    }

    /// The module's factory.
    pub fn factory(&self) -> &ComPtr<IPluginFactory> {
        // The option is only emptied in `drop`.
        self.factory.as_ref().unwrap_or_else(|| unreachable!())
    }
}

impl Drop for Vst3Module {
    fn drop(&mut self) {
        let _step = crate::load_timing::step("module unload");
        if self.is_faulted() {
            // Its code is in an unknown state: no release, no exit function, no unload.
            core::mem::forget(self.factory.take());
            core::mem::forget(self.library.take());
            return;
        }
        let _inside = crate::crash_marker::inside(crate::PluginFormatKind::Vst3, &self.path, "");
        let mut factory = self.factory.take();
        // The last reference to the factory: the module may tear itself down here. A release that
        // faults part way has already taken the pointer out, so it is not released twice.
        let mut faulted = shielded(|| drop(factory.take())).is_err();
        if let Some(exit) = self.exit.take().filter(|_| !faulted) {
            let _exit_step = crate::load_timing::step("module exit function");
            // SAFETY: the factory reference is released and every instance holds an `Arc` to this
            // module, so no plugin object is alive anymore; the library is still loaded.
            faulted = shielded(|| unsafe { exit() }).is_err();
        }
        // `bundleExit` has run: the bundle reference `bundleEntry` received can go.
        #[cfg(target_os = "macos")]
        drop(self.bundle.take());
        if faulted || self.stay_mapped.load(core::sync::atomic::Ordering::Relaxed) {
            // The plug-in's own threads may still run its code; the system unmaps the library
            // when the process ends.
            core::mem::forget(self.library.take());
            return;
        }
        let _free_step = crate::load_timing::step("module library free");
        drop(self.library.take());
    }
}

/// Modules kept loaded for the rest of the session once one of their classes was instantiated
/// (Windows): a module is not unloaded when its last instance goes. Some plug-ins leave threads
/// running for a while after their last instance is released, and unloading the library under
/// them ends the process: one large instrument faulted on its own thread when the library was
/// freed right after its instance went, and not when it was freed 15 s later. The legacy host kept modules loaded for the session as well and called `ExitDll` at shutdown.
/// [`release_session_modules`] calls the exit functions; the libraries themselves stay mapped
/// until the process ends.
static HELD_UNTIL_SHUTDOWN: std::sync::Mutex<Vec<(PathBuf, std::sync::Arc<Vst3Module>)>> =
    std::sync::Mutex::new(Vec::new());

fn held() -> std::sync::MutexGuard<'static, Vec<(PathBuf, std::sync::Arc<Vst3Module>)>> {
    HELD_UNTIL_SHUTDOWN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Keeps `module` (loaded from `key`) loaded until [`release_session_modules`]. Windows only;
/// elsewhere modules still unload with their last instance.
pub(crate) fn hold_until_shutdown(key: &Path, module: &std::sync::Arc<Vst3Module>) {
    if !cfg!(windows) {
        return;
    }
    let mut kept = held();
    if !kept.iter().any(|(_, m)| std::sync::Arc::ptr_eq(m, module)) {
        module
            .stay_mapped
            .store(true, core::sync::atomic::Ordering::Relaxed);
        kept.push((key.to_path_buf(), std::sync::Arc::clone(module)));
    }
}

/// Libraries mapped ahead of their load by [`map_ahead`], by binary path.
static MAPPED_AHEAD: std::sync::Mutex<Vec<(PathBuf, libloading::Library)>> =
    std::sync::Mutex::new(Vec::new());

fn mapped_ahead() -> std::sync::MutexGuard<'static, Vec<(PathBuf, libloading::Library)>> {
    MAPPED_AHEAD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Maps the library of the VST3 module at `path` on the calling thread, ahead of its
/// [`Vst3Module::load`] (the system loader of a large plug-in library held the main thread
/// for seconds at start-up). Only the library is mapped and its initialisers run (the system
/// loader); the module's entry function (`InitDll`) and its factory are not called: they stay
/// with [`Vst3Module::load`] on the plug-in main thread, whose own library load then only takes
/// another reference. The mapping is kept until that load (which lets it go) or, when no load
/// comes, until the process ends: a library is never unloaded from here.
///
/// Call it from a background thread, at most once per module at a time; a module mapped ahead
/// already returns at once. The crash marker names the module while the loader runs.
///
/// # Errors
/// [`PluginError::LoadFailed`] when the bundle has no library for this platform or the system
/// loader refuses it (the later load reports the same error).
pub fn map_ahead(path: &Path) -> Result<(), PluginError> {
    let binary = resolve_binary(path)?;
    if mapped_ahead().iter().any(|(b, _)| *b == binary) {
        return Ok(());
    }
    let _inside = crate::crash_marker::inside(crate::PluginFormatKind::Vst3, path, "");
    // Not shielded, as in `Vst3Module::load`: the system loader handles the initialisers'
    // exceptions under its own lock.
    // SAFETY: mapping a plug-in library runs its initialisers; this is the documented purpose of
    // hosting. Its entry function and factory are not called here.
    let library = unsafe { libloading::Library::new(&binary) }
        .map_err(|e| PluginError::LoadFailed(format!("{}: {e}", binary.display())))?;
    let mut ahead = mapped_ahead();
    if ahead.iter().any(|(b, _)| *b == binary) {
        // Mapped by another thread meanwhile: this reference goes (the library stays mapped).
        drop(ahead);
        drop(library);
    } else {
        ahead.push((binary, library));
    }
    Ok(())
}

/// Lets the mapping [`map_ahead`] kept for `binary` go, once the module's own load holds the
/// library (a reference count drop: the library stays mapped).
fn take_mapped_ahead(binary: &Path) {
    let gone = {
        let mut ahead = mapped_ahead();
        ahead
            .iter()
            .position(|(b, _)| b == binary)
            .map(|i| ahead.swap_remove(i))
    };
    drop(gone);
}

/// Whether the library of `path` is mapped ahead and waits for its load (tests, diagnostics).
#[must_use]
pub fn is_mapped_ahead(path: &Path) -> bool {
    resolve_binary(path).is_ok_and(|binary| mapped_ahead().iter().any(|(b, _)| *b == binary))
}

/// The module kept for the session under `key`, if any.
pub(crate) fn held_module(key: &Path) -> Option<std::sync::Arc<Vst3Module>> {
    held()
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, m)| std::sync::Arc::clone(m))
}

/// Lets the modules kept for the session go: a module no instance uses any more calls its exit
/// function now, on the calling thread; one still in use does so with its last instance. Their
/// libraries stay mapped until the process ends. The application calls this once at shutdown,
/// on the main thread, after its plug-in instances are gone (exit functions must run while the
/// process is still whole); worker processes call it before they end normally. CLAP modules
/// kept for the session end here too ([`crate::clap::release_session_entries`]). Each exit runs
/// under the crash shield.
///
/// Returns how many modules did not end here: still in use, or faulted (their exit function is
/// never called). Their libraries are still mapped when the process ends, and the system then
/// runs their static teardown without their exit function having run: some plug-ins fault there
/// (0xC0000005 or 0x80000003 at process exit, none when their exit function ran first). With a non-zero count the application ends
/// with [`end_process_without_module_teardown`] once its own files are written.
pub fn release_session_modules() -> usize {
    let kept = std::mem::take(&mut *held());
    let left = kept
        .iter()
        .filter(|(_, m)| std::sync::Arc::strong_count(m) > 1 || m.is_faulted())
        .count();
    drop(kept);
    // CLAP modules are kept the same way.
    left + crate::clap::release_session_entries()
}

/// Ends the process now with `code`, without the system's teardown of the loaded plug-in
/// libraries (and without any destructor or exit routine of this process): for an application
/// whose [`release_session_modules`] could not end every module. Everything the application
/// keeps must be written before this call.
pub fn end_process_without_module_teardown(code: i32) -> ! {
    crate::scan::end_process_now(code)
}

// SAFETY: the module only exposes the factory, whose methods are documented as callable from the
// main thread; the host serialises those calls. The library handle itself is thread-agnostic.
unsafe impl Send for Vst3Module {}
// SAFETY: see `Send`; shared access only reads immutable paths and the factory pointer.
unsafe impl Sync for Vst3Module {}

/// [`crate::shield::call`] for module code. In an ordinary scan worker a fault ends the process
/// instead ([`crate::scan::end_worker_on_fault`]), so the scanner still sees the crash.
fn shielded<R>(f: impl FnMut() -> R) -> Result<R, crate::shield::Fault> {
    crate::shield::call(f).inspect_err(crate::scan::end_worker_on_fault)
}
