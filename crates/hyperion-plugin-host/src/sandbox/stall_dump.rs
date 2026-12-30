//! Minidumps of a sandbox process whose control call stalls (developer diagnostics).
//!
//! With the environment variable [`STALL_DUMP_ENV`] naming a folder, a control call still
//! unanswered after [`STALL_DUMP_AFTER`] writes one minidump of the sandbox process (threads,
//! stacks and module list, no heap) into that folder, and a call that times out writes a second
//! one just before the process is killed. A debugger then shows where the stalled thread waits
//! (`cdb -z <file> -c "~*k; q"`). Without the variable nothing is written. Control threads only.

use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use windows_sys::Win32::Foundation::HANDLE;

/// Folder for stall minidumps; unset: no dumps.
pub const STALL_DUMP_ENV: &str = "HYPERION_SANDBOX_STALL_DUMP";

/// How long a control call waits before its sandbox process is dumped.
pub const STALL_DUMP_AFTER: Duration = Duration::from_secs(3);

/// `MINIDUMP_TYPE`: thread information and unloaded modules on top of the normal dump.
const DUMP_TYPE: i32 = 0x1000 | 0x20;

#[link(name = "dbghelp")]
unsafe extern "system" {
    fn MiniDumpWriteDump(
        process: HANDLE,
        process_id: u32,
        file: HANDLE,
        dump_type: i32,
        exception: *const core::ffi::c_void,
        user_stream: *const core::ffi::c_void,
        callback: *const core::ffi::c_void,
    ) -> i32;
}

/// The dump folder, read once.
fn folder() -> Option<&'static PathBuf> {
    static FOLDER: OnceLock<Option<PathBuf>> = OnceLock::new();
    FOLDER
        .get_or_init(|| {
            std::env::var_os(STALL_DUMP_ENV)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .as_ref()
}

/// Whether stall dumps are on.
pub(super) fn enabled() -> bool {
    folder().is_some()
}

/// File name of one dump: process id, what the call waited on, how long.
fn file_name(pid: u32, step: &str, waited: Duration) -> String {
    let step: String = step
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("sandbox-{pid}-{step}-{}ms.dmp", waited.as_millis())
}

/// Writes a dump of process `process` (id `pid`) named after `step` and `waited`; returns the
/// file, or `None` when dumps are off or the dump failed (a diagnostic: failures are not
/// reported further). The caller keeps `process` open until this returns.
pub(super) fn dump(process: HANDLE, pid: u32, step: &str, waited: Duration) -> Option<PathBuf> {
    let folder = folder()?;
    std::fs::create_dir_all(folder).ok()?;
    let path = folder.join(file_name(pid, step, waited));
    let file = std::fs::File::create(&path).ok()?;
    // SAFETY: `process` stays open for the whole call (the caller's promise) and the file
    // handle is owned by the `File` above; the optional parameters are null.
    let ok = unsafe {
        MiniDumpWriteDump(
            process,
            pid,
            file.as_raw_handle() as HANDLE,
            DUMP_TYPE,
            core::ptr::null(),
            core::ptr::null(),
            core::ptr::null(),
        )
    };
    (ok != 0).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dump_names_carry_the_pid_the_step_and_the_wait() {
        assert_eq!(
            file_name(42, "module LoadLibrary", Duration::from_millis(3001)),
            "sandbox-42-module-LoadLibrary-3001ms.dmp"
        );
    }
}
