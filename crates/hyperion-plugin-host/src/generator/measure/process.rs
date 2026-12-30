//! The process a preset is measured in.
//!
//! - Windows: it is started at a low priority on a desktop of its own that is never switched
//!   to, so a window the plug-in opens exists but is never on the screen, takes no focus and is
//!   found by [`WorkerProcess::window_visible`]. It ends with the application (the scan
//!   workers' job object). Without such a desktop nothing is started.
//! - Linux and macOS: it lowers its own priority and watches its parent
//!   ([`lower_own_priority`]). On Linux it gets no display server, so no window can open; on
//!   macOS a window is not found.

#[cfg(windows)]
pub(super) use windows::WorkerProcess;
#[cfg(windows)]
pub(crate) use windows::{own_usage, own_window_visible};

#[cfg(unix)]
pub(super) use unix::WorkerProcess;
#[cfg(unix)]
pub(crate) use unix::{lower_own_priority, own_usage, own_window_visible};

/// The priority is given at the start.
#[cfg(windows)]
pub(crate) fn lower_own_priority() {}

#[cfg(windows)]
mod windows {
    use std::ffi::{OsStr, OsString, c_void};
    use std::io;
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::io::{AsHandle as _, AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    use std::path::Path;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{FILETIME, HANDLE, HWND, LPARAM, RECT, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessW,
        GetCurrentProcess, GetExitCodeProcess, GetProcessTimes, GetSystemTimes,
        PROCESS_INFORMATION, ResumeThread, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible, WNDENUMPROC,
    };

    use crate::generator::measure::clock::Usage;

    /// All rights of a desktop (`GENERIC_ALL`).
    const DESKTOP_ALL: u32 = 0x1000_0000;
    /// Helper windows of plug-ins and of the system are often visible but this small.
    const LARGEST_HELPER: i32 = 2;

    // Declared here instead of through the `Win32_System_StationsAndDesktops` feature of
    // `windows-sys`, which only this module would use.
    #[link(name = "user32")]
    unsafe extern "system" {
        fn CreateDesktopW(
            name: *const u16,
            device: *const u16,
            mode: *const c_void,
            flags: u32,
            access: u32,
            security: *const c_void,
        ) -> *mut c_void;
        fn CloseDesktop(desktop: *mut c_void) -> i32;
        fn EnumDesktopWindows(desktop: *mut c_void, found: WNDENUMPROC, context: LPARAM) -> i32;
    }

    /// A desktop nobody sees; closed when dropped (the system keeps it while a process uses it).
    struct Desktop {
        handle: *mut c_void,
        name: Vec<u16>,
    }

    impl Desktop {
        fn create() -> io::Result<Self> {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let name = format!(
                "HyperionMeasure-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            let name = wide(OsStr::new(&name));
            // SAFETY: `name` is NUL-terminated and outlives the call; the other pointers may
            // be null.
            let handle = unsafe {
                CreateDesktopW(
                    name.as_ptr(),
                    core::ptr::null(),
                    core::ptr::null(),
                    0,
                    DESKTOP_ALL,
                    core::ptr::null(),
                )
            };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { handle, name })
        }
    }

    impl Drop for Desktop {
        fn drop(&mut self) {
            // SAFETY: the open desktop handle of this object, closed once.
            unsafe { CloseDesktop(self.handle) };
        }
    }

    /// A running measurement worker; ended when dropped.
    pub(in super::super) struct WorkerProcess {
        process: OwnedHandle,
        desktop: Desktop,
    }

    impl WorkerProcess {
        pub(in super::super) fn start(program: &Path, args: &[OsString]) -> io::Result<Self> {
            let mut desktop = Desktop::create()?;
            let application = wide(program.as_os_str());
            let mut command = command_line(program.as_os_str(), args);
            let startup = STARTUPINFOW {
                cb: u32::try_from(size_of::<STARTUPINFOW>()).unwrap_or(0),
                lpDesktop: desktop.name.as_mut_ptr(),
                ..STARTUPINFOW::default()
            };
            let mut started = PROCESS_INFORMATION::default();
            // SAFETY: the strings are NUL-terminated and, like the structs, outlive the call;
            // the command line is writable as the call requires; no handle is inherited.
            let ok = unsafe {
                CreateProcessW(
                    application.as_ptr(),
                    command.as_mut_ptr(),
                    core::ptr::null(),
                    core::ptr::null(),
                    0,
                    CREATE_NO_WINDOW | CREATE_SUSPENDED | BELOW_NORMAL_PRIORITY_CLASS,
                    core::ptr::null(),
                    core::ptr::null(),
                    &raw const startup,
                    &raw mut started,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: both handles were just given to this process and are owned from here on.
            let (process, thread) = unsafe {
                (
                    OwnedHandle::from_raw_handle(started.hProcess),
                    OwnedHandle::from_raw_handle(started.hThread),
                )
            };
            crate::scan::bound::bind_handle_to_host(process.as_handle());
            let worker = Self { process, desktop };
            // SAFETY: the live main thread of the new process, suspended until now.
            if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            Ok(worker)
        }

        /// `None` while it runs, then its exit code.
        pub(in super::super) fn exit_code(&mut self) -> Option<Option<i32>> {
            if !self.ended_within(0) {
                return None;
            }
            let mut code = 0u32;
            // SAFETY: a live process handle and a valid out pointer.
            let ok = unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &raw mut code) };
            Some((ok != 0).then_some(code.cast_signed()))
        }

        /// Whether a window is open on the worker's desktop.
        pub(in super::super) fn window_visible(&self) -> bool {
            let mut search = Search {
                process: None,
                found: false,
            };
            // SAFETY: a live desktop handle; `search` outlives the call, which is over when it
            // returns.
            unsafe {
                EnumDesktopWindows(
                    self.desktop.handle,
                    Some(look_at),
                    (&raw mut search) as LPARAM,
                );
            }
            search.found
        }

        /// The processor time used until now.
        pub(in super::super) fn usage(&self) -> Option<Usage> {
            // SAFETY: a live process handle.
            unsafe { usage_of(self.process.as_raw_handle()) }
        }

        fn ended_within(&self, ms: u32) -> bool {
            // SAFETY: a live process handle.
            unsafe { WaitForSingleObject(self.process.as_raw_handle(), ms) == WAIT_OBJECT_0 }
        }
    }

    impl Drop for WorkerProcess {
        fn drop(&mut self) {
            if !self.ended_within(0) {
                // SAFETY: the live process this object started.
                unsafe { TerminateProcess(self.process.as_raw_handle(), 1) };
                let limit = u32::try_from(crate::scan::REAP_LIMIT.as_millis()).unwrap_or(5000);
                self.ended_within(limit);
            }
        }
    }

    /// Whether this process shows a window on its desktop.
    pub(crate) fn own_window_visible() -> bool {
        let mut search = Search {
            process: Some(std::process::id()),
            found: false,
        };
        // SAFETY: `search` outlives the call, which is over when it returns.
        unsafe { EnumWindows(Some(look_at), (&raw mut search) as LPARAM) };
        search.found
    }

    /// The processor time used until now, for this process.
    pub(crate) fn own_usage() -> Option<Usage> {
        // SAFETY: the pseudo handle of this process is always valid.
        unsafe { usage_of(GetCurrentProcess()) }
    }

    /// # Safety
    /// `process` is a live process handle that may be queried.
    unsafe fn usage_of(process: HANDLE) -> Option<Usage> {
        let mut times = [FILETIME::default(); 7];
        let [idle, kernel, user, created, exited, own_kernel, own_user] = &mut times;
        // SAFETY: the handle is the caller's promise; every pointer is a valid out pointer.
        let ok = unsafe {
            GetSystemTimes(&raw mut *idle, &raw mut *kernel, &raw mut *user) != 0
                && GetProcessTimes(
                    process,
                    &raw mut *created,
                    &raw mut *exited,
                    &raw mut *own_kernel,
                    &raw mut *own_user,
                ) != 0
        };
        let [idle, kernel, user, _, _, own_kernel, own_user] = times.map(duration);
        // The system counts idle time as kernel time.
        ok.then_some(Usage {
            total: kernel + user,
            idle,
            own: own_kernel + own_user,
        })
    }

    /// The system counts in steps of 100 ns.
    fn duration(time: FILETIME) -> Duration {
        let ticks = (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
        Duration::from_micros(ticks / 10)
    }

    struct Search {
        /// Only windows of this process.
        process: Option<u32>,
        found: bool,
    }

    unsafe extern "system" fn look_at(window: HWND, context: LPARAM) -> i32 {
        // SAFETY: `context` is the `Search` of the enumerating call, used by nobody else
        // during it.
        let search = unsafe { &mut *(context as *mut Search) };
        let mut owner = 0u32;
        let mut area = RECT::default();
        // SAFETY: the system passes a window handle; a window that is gone by now makes the
        // calls fail. The out pointers are valid.
        let shown = unsafe {
            GetWindowThreadProcessId(window, &raw mut owner);
            IsWindowVisible(window) != 0 && GetWindowRect(window, &raw mut area) != 0
        };
        let large =
            area.right - area.left > LARGEST_HELPER && area.bottom - area.top > LARGEST_HELPER;
        search.found = shown && large && search.process.is_none_or(|p| p == owner);
        i32::from(!search.found)
    }

    fn wide(text: &OsStr) -> Vec<u16> {
        text.encode_wide().chain([0]).collect()
    }

    /// The command line the C runtime and Rust split into exactly these arguments.
    fn command_line(program: &OsStr, args: &[OsString]) -> Vec<u16> {
        let mut line = Vec::new();
        // A program name ends at its closing quote; it cannot contain one.
        line.push(u16::from(b'"'));
        line.extend(program.encode_wide());
        line.push(u16::from(b'"'));
        for arg in args {
            line.push(u16::from(b' '));
            quote(arg, &mut line);
        }
        line.push(0);
        line
    }

    fn quote(arg: &OsStr, line: &mut Vec<u16>) {
        const QUOTE: u16 = b'"' as u16;
        const BACKSLASH: u16 = b'\\' as u16;
        line.push(QUOTE);
        let mut backslashes = 0;
        for unit in arg.encode_wide() {
            if unit == QUOTE {
                // The backslashes before a quote and the quote itself are escaped.
                line.extend(core::iter::repeat_n(BACKSLASH, backslashes + 1));
            }
            backslashes = if unit == BACKSLASH {
                backslashes + 1
            } else {
                0
            };
            line.push(unit);
        }
        // So are the ones before the closing quote.
        line.extend(core::iter::repeat_n(BACKSLASH, backslashes));
        line.push(QUOTE);
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn arguments_are_quoted_for_the_c_runtime() {
            let line = command_line(
                OsStr::new("C:\\My Apps\\a.exe"),
                &[
                    OsString::from("--input=C:\\a b\\"),
                    OsString::from("say \"hi\\\""),
                    OsString::new(),
                ],
            );
            assert_eq!(line.last(), Some(&0));
            assert_eq!(
                String::from_utf16(&line[..line.len() - 1]).unwrap(),
                "\"C:\\My Apps\\a.exe\" \"--input=C:\\a b\\\\\" \"say \\\"hi\\\\\\\"\" \"\""
            );
        }

        #[test]
        fn a_process_runs_on_its_own_desktop_and_is_ended() {
            let system = std::env::var_os("SystemRoot").unwrap();
            let ping = Path::new(&system).join("System32\\PING.EXE");
            let args = |count: &str| ["-n", count, "127.0.0.1"].map(OsString::from);
            let mut worker = WorkerProcess::start(&ping, &args("30")).unwrap();
            assert_eq!(worker.exit_code(), None);
            assert!(!worker.window_visible());
            let used = worker.usage().unwrap();
            assert!(used.own < used.total && used.idle <= used.total);
            assert!(own_usage().unwrap().total >= used.total);
            let begun = std::time::Instant::now();
            drop(worker);
            assert!(begun.elapsed() < crate::scan::REAP_LIMIT, "killed at once");

            let mut worker = WorkerProcess::start(&ping, &args("1")).unwrap();
            assert!(worker.ended_within(30_000));
            assert_eq!(worker.exit_code(), Some(Some(0)));
            assert!(WorkerProcess::start(Path::new("C:\\no such program.exe"), &[]).is_err());
        }
    }
}

#[cfg(unix)]
mod unix {
    use std::ffi::OsString;
    use std::io;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};

    use crate::generator::measure::clock::Usage;

    /// Added to the worker's niceness.
    const NICE: i32 = 10;

    unsafe extern "C" {
        fn nice(increment: i32) -> i32;
    }

    /// A running measurement worker; ended when dropped.
    pub(in super::super) struct WorkerProcess(Child);

    impl WorkerProcess {
        pub(in super::super) fn start(program: &Path, args: &[OsString]) -> io::Result<Self> {
            let mut command = Command::new(program);
            command
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY");
            command.spawn().map(Self)
        }

        /// `None` while it runs, then its exit code (`None`: ended by a signal).
        pub(in super::super) fn exit_code(&mut self) -> Option<Option<i32>> {
            match self.0.try_wait() {
                Ok(None) => None,
                Ok(Some(status)) => Some(status.code()),
                Err(_) => Some(None),
            }
        }

        /// Not known on these systems (see the module documentation).
        #[allow(clippy::unused_self, reason = "same interface as on Windows")]
        pub(in super::super) fn window_visible(&self) -> bool {
            false
        }

        /// Not asked: a niceness still gets its share of a busy computer.
        #[allow(clippy::unused_self, reason = "same interface as on Windows")]
        pub(in super::super) fn usage(&self) -> Option<Usage> {
            None
        }
    }

    impl Drop for WorkerProcess {
        fn drop(&mut self) {
            crate::scan::kill_and_reap(&mut self.0);
        }
    }

    /// Not known on these systems (see the module documentation).
    pub(crate) fn own_window_visible() -> bool {
        false
    }

    /// Not asked, as [`WorkerProcess::usage`].
    pub(crate) fn own_usage() -> Option<Usage> {
        None
    }

    /// In the worker: gives way to the rest of the system.
    pub(crate) fn lower_own_priority() {
        // SAFETY: a plain system call without pointers; a refusal changes nothing.
        unsafe { nice(NICE) };
    }
}
