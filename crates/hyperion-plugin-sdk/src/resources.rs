//! Where the running module lives: its own file and its bundle's `Contents/Resources` folder
//! (the place for samples, presets and other files that ship with the plug-in).
//!
//! FFI: one OS call that maps an address inside this module to the module (`GetModuleHandleExW` +
//! `GetModuleFileNameW` on Windows, `dladdr` elsewhere). Called off the audio thread only.

use std::path::{Path, PathBuf};

/// The file of the module (DLL, shared object or bundle binary) this code is linked into; the
/// test executable when the SDK is linked into a test.
#[must_use]
pub fn module_file() -> Option<PathBuf> {
    imp::module_file()
}

/// The `Contents/Resources` folder of the bundle around `module`
/// (`<bundle>/Contents/<arch>/<binary>`), when it exists.
#[must_use]
pub fn resources_of(module: &Path) -> Option<PathBuf> {
    let res = module.parent()?.parent()?.join("Resources");
    res.is_dir().then_some(res)
}

/// The `Contents/Resources` folder of the bundle this module was loaded from.
#[must_use]
pub fn bundle_resources() -> Option<PathBuf> {
    resources_of(&module_file()?)
}

#[cfg(windows)]
mod imp {
    use std::ffi::{OsString, c_void};
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;

    type Hmodule = *mut c_void;
    const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u32 = 0x2;
    const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x4;
    /// The longest extended-length path, in UTF-16 units.
    const MAX_UNITS: usize = 32_768;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleExW(flags: u32, name: *const u16, module: *mut Hmodule) -> i32;
        fn GetModuleFileNameW(module: Hmodule, file: *mut u16, size: u32) -> u32;
    }

    pub(super) fn module_file() -> Option<PathBuf> {
        let anchor = module_file as fn() -> Option<PathBuf> as *const u16;
        let mut module: Hmodule = std::ptr::null_mut();
        // SAFETY: with FROM_ADDRESS the name argument is an address, not a string; `anchor` is a
        // function of this module, so the module stays loaded while this code runs, and
        // UNCHANGED_REFCOUNT takes no reference that would need releasing. `module` is a valid
        // out-pointer for the call.
        let ok = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                    | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                anchor,
                &raw mut module,
            )
        };
        if ok == 0 || module.is_null() {
            return None;
        }
        let mut buf = vec![0u16; 1024];
        loop {
            let size = u32::try_from(buf.len()).ok()?;
            // SAFETY: `module` is the live module found above; `buf` is writable for `size` units.
            let n = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), size) } as usize;
            if n == 0 {
                return None;
            }
            if n < buf.len() {
                return Some(PathBuf::from(OsString::from_wide(&buf[..n])));
            }
            if buf.len() >= MAX_UNITS {
                return None;
            }
            buf.resize(buf.len() * 2, 0);
        }
    }
}

#[cfg(unix)]
mod imp {
    use std::ffi::{CStr, OsStr, c_char, c_int, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    #[repr(C)]
    struct DlInfo {
        dli_fname: *const c_char,
        dli_fbase: *mut c_void,
        dli_sname: *const c_char,
        dli_saddr: *mut c_void,
    }

    #[cfg_attr(target_os = "linux", link(name = "dl"))]
    unsafe extern "C" {
        fn dladdr(addr: *const c_void, info: *mut DlInfo) -> c_int;
    }

    pub(super) fn module_file() -> Option<PathBuf> {
        let anchor = module_file as fn() -> Option<PathBuf> as *const c_void;
        let mut info = DlInfo {
            dli_fname: std::ptr::null(),
            dli_fbase: std::ptr::null_mut(),
            dli_sname: std::ptr::null(),
            dli_saddr: std::ptr::null_mut(),
        };
        // SAFETY: `anchor` is an address inside this loaded module; `info` is a valid out-pointer.
        let ok = unsafe { dladdr(anchor, &raw mut info) };
        if ok == 0 || info.dli_fname.is_null() {
            return None;
        }
        // SAFETY: on success `dli_fname` is a NUL-terminated path owned by the loader, valid while
        // the module is loaded (it is: this code runs from it); it is copied at once.
        let name = unsafe { CStr::from_ptr(info.dli_fname) };
        Some(PathBuf::from(OsStr::from_bytes(name.to_bytes())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_module_file_is_the_running_binary() {
        let file = module_file().expect("module file");
        let exe = std::env::current_exe().expect("exe");
        assert_eq!(
            file.canonicalize().expect("canonical module"),
            exe.canonicalize().expect("canonical exe")
        );
    }

    #[test]
    fn resources_sit_next_to_the_arch_folder() {
        let dir = std::env::temp_dir().join(format!("hyp-sdk-res-{}", std::process::id()));
        let bin = dir.join("X.vst3/Contents/x86_64-win");
        std::fs::create_dir_all(&bin).expect("dirs");
        assert_eq!(resources_of(&bin.join("X.vst3")), None, "no Resources yet");
        std::fs::create_dir_all(dir.join("X.vst3/Contents/Resources")).expect("res");
        assert_eq!(
            resources_of(&bin.join("X.vst3")),
            Some(dir.join("X.vst3/Contents/Resources"))
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
