//! The functions of Media Foundation's two libraries (`mfplat.dll`, `mfreadwrite.dll`), looked up
//! when first used instead of imported.
//!
//! The N editions of Windows come without these libraries. A program that imports them does not
//! start there at all; looked up like this, each function returns an error instead and the file
//! goes to FFmpeg. Code that uses Media Foundation must take these functions, not the ones of the
//! same names in the `windows` crate, because a single import of those brings the start-up
//! failure back.

use std::ffi::{CStr, c_void};
use std::sync::OnceLock;

use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFMediaBuffer, IMFMediaType, IMFSample, IMFSinkWriter, IMFSourceReader,
    MF_VERSION,
};
use windows::core::{Error, HRESULT, HSTRING, Interface, PCWSTR, Result, w};
use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};

/// `HRESULT_FROM_WIN32(ERROR_MOD_NOT_FOUND)`.
const LIBRARY_MISSING: HRESULT = HRESULT(0x8007_007E_u32.cast_signed());

type Out = *mut *mut c_void;

/// The entry points, with the signatures of `mfapi.h` and `mfreadwrite.h`.
struct Api {
    startup: unsafe extern "system" fn(u32, u32) -> HRESULT,
    shutdown: unsafe extern "system" fn() -> HRESULT,
    create_media_type: unsafe extern "system" fn(Out) -> HRESULT,
    create_sample: unsafe extern "system" fn(Out) -> HRESULT,
    create_memory_buffer: unsafe extern "system" fn(u32, Out) -> HRESULT,
    create_attributes: unsafe extern "system" fn(Out, u32) -> HRESULT,
    create_source_reader: unsafe extern "system" fn(*const u16, *mut c_void, Out) -> HRESULT,
    create_sink_writer:
        unsafe extern "system" fn(*const u16, *mut c_void, *mut c_void, Out) -> HRESULT,
}

impl Api {
    fn load() -> Option<Self> {
        /// Loads a library from the system folder only; it stays loaded.
        fn library(name: PCWSTR) -> Option<HMODULE> {
            // SAFETY: a null-terminated name in static memory.
            let module = unsafe {
                LoadLibraryExW(name.0, std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32)
            };
            (!module.is_null()).then_some(module)
        }
        /// # Safety
        /// `F` must be the function pointer type of the entry point `name`.
        unsafe fn entry<F: Copy>(module: HMODULE, name: &CStr) -> Option<F> {
            const { assert!(size_of::<F>() == size_of::<*const c_void>()) };
            // SAFETY: a loaded module and a null-terminated name.
            let found = unsafe { GetProcAddress(module, name.as_ptr().cast()) }?;
            // SAFETY: both are function pointers of one size; the caller vouches for the type.
            Some(unsafe { std::mem::transmute_copy(&found) })
        }
        let platform = library(w!("mfplat.dll"))?;
        let read_write = library(w!("mfreadwrite.dll"))?;
        // SAFETY: the field types repeat the headers' declarations of these names.
        unsafe {
            Some(Self {
                startup: entry(platform, c"MFStartup")?,
                shutdown: entry(platform, c"MFShutdown")?,
                create_media_type: entry(platform, c"MFCreateMediaType")?,
                create_sample: entry(platform, c"MFCreateSample")?,
                create_memory_buffer: entry(platform, c"MFCreateMemoryBuffer")?,
                create_attributes: entry(platform, c"MFCreateAttributes")?,
                create_source_reader: entry(read_write, c"MFCreateSourceReaderFromURL")?,
                create_sink_writer: entry(read_write, c"MFCreateSinkWriterFromURL")?,
            })
        }
    }

    fn get() -> Result<&'static Self> {
        static API: OnceLock<Option<Api>> = OnceLock::new();
        #[cfg(test)]
        if tests::HIDDEN.get() {
            return Err(Error::from_hresult(LIBRARY_MISSING));
        }
        API.get_or_init(Self::load)
            .as_ref()
            .ok_or_else(|| Error::from_hresult(LIBRARY_MISSING))
    }
}

/// Runs a call that returns an interface through its last parameter.
///
/// # Safety
/// `call` must store either null or an owned reference to a `T` in its argument.
unsafe fn created<T: Interface>(call: impl FnOnce(Out) -> HRESULT) -> Result<T> {
    let mut raw = std::ptr::null_mut();
    call(&raw mut raw).ok()?;
    if raw.is_null() {
        return Err(Error::empty());
    }
    // SAFETY: the callee stored one owned reference to a `T`.
    Ok(unsafe { T::from_raw(raw) })
}

/// One started Media Foundation, shut down on drop. Objects of Media Foundation must be released
/// before it, so a struct that holds both declares it last.
#[derive(Debug)]
pub struct Session(());

impl Session {
    /// `MFStartup` with `flags` (`MFSTARTUP_FULL`, `MFSTARTUP_LITE`).
    ///
    /// # Errors
    /// When Windows has no Media Foundation or refuses to start it.
    pub fn start(flags: u32) -> Result<Self> {
        let api = Api::get()?;
        // SAFETY: plain initialisation, balanced in `Drop`.
        unsafe { (api.startup)(MF_VERSION, flags) }.ok()?;
        Ok(Self(()))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Ok(api) = Api::get() {
            // SAFETY: balances the successful `MFStartup` of `start`.
            let _ = unsafe { (api.shutdown)() };
        }
    }
}

/// `MFCreateMediaType`.
///
/// # Errors
/// Media Foundation's own.
pub fn create_media_type() -> Result<IMFMediaType> {
    let api = Api::get()?;
    // SAFETY: the function stores a media type.
    unsafe { created(|out| (api.create_media_type)(out)) }
}

/// `MFCreateSample`.
///
/// # Errors
/// Media Foundation's own.
pub fn create_sample() -> Result<IMFSample> {
    let api = Api::get()?;
    // SAFETY: the function stores a sample.
    unsafe { created(|out| (api.create_sample)(out)) }
}

/// `MFCreateMemoryBuffer` of `len` bytes.
///
/// # Errors
/// Media Foundation's own.
pub fn create_memory_buffer(len: u32) -> Result<IMFMediaBuffer> {
    let api = Api::get()?;
    // SAFETY: the function stores a media buffer.
    unsafe { created(|out| (api.create_memory_buffer)(len, out)) }
}

/// `MFCreateAttributes` with room for `size` attributes.
///
/// # Errors
/// Media Foundation's own.
pub fn create_attributes(size: u32) -> Result<IMFAttributes> {
    let api = Api::get()?;
    // SAFETY: the function stores an attribute store.
    unsafe { created(|out| (api.create_attributes)(out, size)) }
}

fn raw(attributes: Option<&IMFAttributes>) -> *mut c_void {
    attributes.map_or(std::ptr::null_mut(), Interface::as_raw)
}

/// `MFCreateSourceReaderFromURL`.
///
/// # Errors
/// Media Foundation's own.
pub fn create_source_reader(
    url: &HSTRING,
    attributes: Option<&IMFAttributes>,
) -> Result<IMFSourceReader> {
    let api = Api::get()?;
    // SAFETY: the name and the attributes outlive the call, which stores a source reader.
    unsafe { created(|out| (api.create_source_reader)(url.as_ptr(), raw(attributes), out)) }
}

/// `MFCreateSinkWriterFromURL` for the file `url`.
///
/// # Errors
/// Media Foundation's own.
pub fn create_sink_writer(
    url: &HSTRING,
    attributes: Option<&IMFAttributes>,
) -> Result<IMFSinkWriter> {
    let api = Api::get()?;
    // SAFETY: the name and the attributes outlive the call, which stores a sink writer; the byte
    // stream may be null.
    unsafe {
        created(|out| {
            (api.create_sink_writer)(url.as_ptr(), std::ptr::null_mut(), raw(attributes), out)
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::Cell;

    thread_local! {
        /// Makes this thread see a Windows N: no Media Foundation.
        pub(crate) static HIDDEN: Cell<bool> = const { Cell::new(false) };
    }

    #[test]
    fn this_program_does_not_import_media_foundation() {
        let program = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        for library in ["mfplat", "mfreadwrite"] {
            // An import table names its libraries in ASCII; the strings above are UTF-16, the
            // ones here lack the ending.
            let name = [library, "DLL"].join(".");
            let imported = program
                .windows(name.len())
                .any(|w| w.eq_ignore_ascii_case(name.as_bytes()));
            assert!(!imported, "{name}");
        }
    }
}
