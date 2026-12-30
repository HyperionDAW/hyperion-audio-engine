//! Crash shield: runs a call into plugin code so that a hardware fault raised inside it (access
//! violation, illegal instruction, integer divide by zero, privileged instruction, ...) comes
//! back as a [`Fault`] instead of terminating the host.
//!
//! On Windows this is structured exception handling (our `__try`/`__except` stub,
//! `native/shield_windows.c`), which also contains C++ exceptions that plug-in code lets escape
//! (`0xE06D7363`). On Linux and macOS it is a signal handler for `SIGSEGV`, `SIGBUS`, `SIGILL`,
//! `SIGFPE` and `SIGTRAP` that jumps back out of the guarded call (`native/shield_posix.c`, a
//! `sigsetjmp` stub, as 1.x did). The handler is installed on
//! the first [`call`] (and again by [`install`]) and passes faults outside guarded calls on to the
//! handler installed before it (a crash reporter), so crash reports stay unchanged. A thread takes
//! an entry in a fixed table of 256 threads on its first guarded call (no thread-local storage:
//! macOS allocates it lazily, which a signal handler must not trigger); with the table full, calls
//! run unguarded. Other platforms run the call unprotected; [`PROTECTED`] tells callers which case
//! applies.
//!
//! A plugin that faulted is in an unknown state. Adapters follow the legacy "poisoned plugin"
//! policy: the instance is never called again (no process, prepare, release, bus, state, editor
//! or teardown call), its outputs stay silent, saves return the last known state, and its objects
//! and module are leaked when the instance is dropped.
//!
//! A stack overflow is reported as [`STACK_OVERFLOW`] on every platform.
//! - Windows: the overflow uses up the thread's guard page. After the faulting frames are unwound
//!   the shield restores it (CRT `_resetstkoflw`), so a later overflow on the same thread is
//!   contained as well instead of terminating the process. When the guard page cannot be
//!   restored, the thread is marked unusable: from then on [`call`] refuses to run plugin code on
//!   it and returns the stack overflow fault right away ([`thread_usable`]); the engine should
//!   retire such a thread.
//! - POSIX: the guard page stays in place, but the signal handler needs an alternate signal stack
//!   to run on. Threads started by Rust have one; give other threads one with [`prepare_thread`]
//!   (on a thread without it, a stack overflow still terminates the process). Linux recognises the
//!   overflow from the faulting stack pointer; macOS reports it as a `SIGSEGV`/`SIGBUS` fault.
//!   [`prepare_thread`] also takes the thread's table entry, so that the first guarded call on an
//!   audio thread does no setup work.
//!
//! The guarded closure must not own values with a `Drop` implementation: when a fault unwinds
//! through it, destructors of the closure's frame do not run (the MSVC unwinder skips Rust
//! frames for structured exceptions; the POSIX jump skips every frame). Closures in this crate
//! only make the raw plugin call. On Linux and macOS a C++ exception escaping a plugin is not a
//! signal: it still terminates the process, as it did in the legacy host (Windows contains it, see
//! above). There, a plugin that relies on catching its own `SIGSEGV`s inside a guarded call (some
//! JIT runtimes) is poisoned instead. The shield does not allocate, lock or make system calls on
//! the non-faulting path (thread-local reads and one atomic load), so it is real-time safe.

use core::fmt;

/// `true` when [`call`] actually contains faults on this platform.
pub const PROTECTED: bool = cfg!(any(windows, target_os = "linux", target_os = "macos"));

/// Code of a contained stack overflow on every platform (Windows `EXCEPTION_STACK_OVERFLOW`).
pub const STACK_OVERFLOW: u32 = 0xC000_00FD;

/// Pseudo fault code of an instance the host disabled itself
/// (`PluginController::poison`).
pub const HOST_POISONED: u32 = 0;

#[cfg(windows)]
std::thread_local! {
    /// The guard page of this thread's stack could not be restored after an overflow.
    static STACK_LOST: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// A fault raised by plugin code inside [`call`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fault {
    /// Platform fault code: the Windows exception code (such as `0xC0000005`), the POSIX signal
    /// number (such as 11 for `SIGSEGV`), or [`STACK_OVERFLOW`] / [`HOST_POISONED`].
    pub code: u32,
}

impl Fault {
    /// Short name of well-known fault codes.
    pub fn name(&self) -> &'static str {
        match self.code {
            STACK_OVERFLOW => "stack overflow",
            HOST_POISONED => "disabled by the host",
            code => platform_name(code),
        }
    }
}

#[cfg(windows)]
fn platform_name(code: u32) -> &'static str {
    match code {
        0xC000_0005 => "access violation",
        0xC000_001D => "illegal instruction",
        0xC000_0094 => "integer divide by zero",
        0xC000_0096 => "privileged instruction",
        0xC000_008C => "array bounds exceeded",
        0x8000_0002 => "datatype misalignment",
        0x8000_0003 => "breakpoint",
        0xE06D_7363 => "C++ exception",
        _ => "exception",
    }
}

#[cfg(not(windows))]
fn platform_name(code: u32) -> &'static str {
    match code {
        signal::SEGV => "segmentation fault",
        signal::BUS => "bus error",
        signal::ILL => "illegal instruction",
        signal::FPE => "arithmetic fault",
        signal::TRAP => "breakpoint",
        _ => "signal",
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if cfg!(windows) || matches!(self.code, STACK_OVERFLOW | HOST_POISONED) {
            write!(f, "{} (0x{:08X})", self.name(), self.code)
        } else {
            write!(f, "{} (signal {})", self.name(), self.code)
        }
    }
}

/// POSIX signal numbers of the contained faults.
#[cfg(not(windows))]
pub mod signal {
    /// `SIGILL`.
    pub const ILL: u32 = 4;
    /// `SIGTRAP`.
    pub const TRAP: u32 = 5;
    /// `SIGFPE`.
    pub const FPE: u32 = 8;
    /// `SIGSEGV`.
    pub const SEGV: u32 = 11;
    /// `SIGBUS`.
    pub const BUS: u32 = if cfg!(target_os = "macos") { 10 } else { 7 };
}

/// Runs `f`, containing hardware faults raised inside it where the platform allows
/// ([`PROTECTED`]). On a thread whose stack guard was lost (see the module documentation) `f` is
/// not run and the stack overflow fault is returned.
#[cfg(windows)]
#[inline]
pub fn call<R>(f: impl FnMut() -> R) -> Result<R, Fault> {
    if STACK_LOST.get() {
        return Err(Fault {
            code: STACK_OVERFLOW,
        });
    }
    seh::try_call(f).map_err(|code| {
        let fault = Fault { code };
        if fault.code == STACK_OVERFLOW {
            restore_stack_guard();
        }
        fault
    })
}

/// The structured exception handler around plug-in calls (`native/shield_windows.c`).
///
/// The executor uses the `system-unwind` ABI on purpose: a C++ exception thrown by plug-in code
/// unwinds through it to the C handler. Through a plain `extern "system"` executor (as in the
/// `microseh` crate used before) Rust aborts the process instead ("Rust cannot catch foreign
/// exceptions", `0xC0000409`): one plug-in that lets an exception escape ends every host.
#[cfg(windows)]
mod seh {
    use core::ffi::c_void;

    type Executor = unsafe extern "system-unwind" fn(*mut c_void);

    unsafe extern "C" {
        fn hyperion_shield_call(executor: Executor, proc: *mut c_void, code: *mut u32) -> u32;
    }

    /// Runs the closure behind `proc`.
    unsafe extern "system-unwind" fn execute<F: FnMut()>(proc: *mut c_void) {
        // SAFETY: `try_call` passes a pointer to a live `F` for the duration of the call.
        unsafe { (*proc.cast::<F>())() }
    }

    fn run<F: FnMut()>(proc: &mut F) -> Result<(), u32> {
        let mut code = 0u32;
        // SAFETY: `proc` outlives the call; `execute::<F>` reads it back as the same type.
        let caught =
            unsafe { hyperion_shield_call(execute::<F>, (proc as *mut F).cast(), &raw mut code) };
        if caught == 0 { Ok(()) } else { Err(code) }
    }

    /// Runs `f`; the exception code when an exception ended it.
    pub(super) fn try_call<R>(mut f: impl FnMut() -> R) -> Result<R, u32> {
        let mut result = None;
        run(&mut || result = Some(f()))?;
        // The closure ran to its end, so it stored a value.
        result.ok_or(0)
    }
}

/// Description of the last C++ exception (code `0xE06D7363`) the shield contained on this
/// thread: the thrown type's decorated name and, for a `std::exception`, its `what()` text, e.g.
/// `.?AVruntime_error@std@@: license not found`. `None` when there is none or it could not be
/// read. Allocates: call it off the audio thread, right after the faulted [`call`].
#[cfg(windows)]
pub fn cpp_exception_detail() -> Option<String> {
    unsafe extern "C" {
        fn hyperion_shield_cpp_detail() -> *const core::ffi::c_char;
    }
    // SAFETY: the C side returns this thread's NUL-terminated buffer, which outlives the read.
    let text = unsafe { core::ffi::CStr::from_ptr(hyperion_shield_cpp_detail()) };
    let text = text.to_string_lossy();
    (!text.is_empty()).then(|| text.into_owned())
}

/// No C++ exception descriptions off Windows.
#[cfg(not(windows))]
pub fn cpp_exception_detail() -> Option<String> {
    None
}

/// Where the last fault the shield contained on this thread happened, for diagnostics: the module
/// file name and the offset of the faulting instruction in it, and for an access violation the
/// access kind and the address touched, then the callers above it (x64), e.g.
/// `at Foo.vst3+0x1A2B3C, read of 0x0000000000000008, called from Foo.vst3+0x1200 < ...`.
/// `None` when nothing was contained on this thread. Calls the loader and allocates: call it off
/// the audio thread, on the thread that faulted.
#[cfg(windows)]
pub fn last_fault_site() -> Option<String> {
    #[repr(C)]
    #[derive(Default)]
    struct Site {
        pc: u64,
        access: u64,
        target: u64,
        has_target: u32,
        frames: u32,
        callers: [u64; 12],
    }
    unsafe extern "C" {
        fn hyperion_shield_fault_site(site: *mut Site) -> u32;
    }
    let mut site = Site::default();
    // SAFETY: valid out-pointer for the call.
    if unsafe { hyperion_shield_fault_site(&raw mut site) } == 0 {
        return None;
    }
    let mut text = format!("at {}", code_location(site.pc));
    if site.has_target != 0 {
        let kind = match site.access {
            0 => "read",
            1 => "write",
            8 => "execute",
            _ => "access",
        };
        text.push_str(&format!(", {kind} of 0x{:016X}", site.target));
    }
    let frames = usize::try_from(site.frames)
        .unwrap_or(0)
        .min(site.callers.len());
    if frames > 0 {
        let callers: Vec<String> = site.callers[..frames]
            .iter()
            .map(|&pc| code_location(pc))
            .collect();
        text.push_str(&format!(", called from {}", callers.join(" < ")));
    }
    Some(text)
}

/// No fault sites off Windows.
#[cfg(not(windows))]
pub fn last_fault_site() -> Option<String> {
    None
}

/// For developer tools: when a fault no shield contains is about to end the process, `report`
/// runs on the faulting thread with the exception code; `last_fault_site` there names the site.
/// The process still ends afterwards. The report runs in a broken process: keep it to writing a
/// line. Replaces the process's last-chance exception filter.
#[cfg(windows)]
pub fn report_unhandled_faults(report: extern "C" fn(code: u32)) {
    unsafe extern "C" {
        fn hyperion_shield_report_unhandled(report: extern "C" fn(code: u32));
    }
    // SAFETY: stores a plain function pointer and installs the filter; no other state.
    unsafe { hyperion_shield_report_unhandled(report) };
}

/// No last-chance reports off Windows.
#[cfg(not(windows))]
pub fn report_unhandled_faults(_report: extern "C" fn(code: u32)) {}

/// `module+0xOFFSET` for a code address (the module's file name only), or the bare address when
/// no loaded module holds it. Calls the loader: never on the audio thread.
#[cfg(windows)]
pub fn code_location(pc: u64) -> String {
    unsafe extern "C" {
        fn hyperion_module_of(pc: u64, path: *mut u16, path_len: u32, offset: *mut u64) -> u32;
    }
    let mut path = [0u16; 520];
    let mut offset = 0u64;
    // SAFETY: `path` holds `path.len()` units and `offset` is a valid out-pointer.
    let found = unsafe {
        hyperion_module_of(
            pc,
            path.as_mut_ptr(),
            u32::try_from(path.len()).unwrap_or(0),
            &raw mut offset,
        )
    };
    let len = path.iter().position(|&c| c == 0).unwrap_or(path.len());
    let full = String::from_utf16_lossy(&path[..len]);
    match full.rsplit(['\\', '/']).next() {
        Some(module) if found != 0 && !module.is_empty() => format!("{module}+0x{offset:X}"),
        _ => format!("0x{pc:016X}"),
    }
}

/// The bare address off Windows.
#[cfg(not(windows))]
pub fn code_location(pc: u64) -> String {
    format!("0x{pc:016X}")
}

/// Call stack of another thread of this process, innermost frame first, each as
/// [`code_location`]: the thread is suspended for the walk and resumed. For developer tools that
/// watch a plug-in call which stopped answering (what is it waiting on?). `tid` is the OS thread
/// id ([`current_thread_id`] on that thread). Empty when the thread could not be walked (x64
/// Windows only). Never call it for the calling thread itself.
#[cfg(windows)]
pub fn thread_stack(tid: u32, max_frames: usize) -> Vec<String> {
    unsafe extern "C" {
        fn hyperion_thread_stack(tid: u32, pcs: *mut u64, max: u32) -> u32;
    }
    let mut pcs = vec![0u64; max_frames.clamp(1, 256)];
    // SAFETY: `pcs` holds `pcs.len()` entries.
    let n = unsafe {
        hyperion_thread_stack(tid, pcs.as_mut_ptr(), u32::try_from(pcs.len()).unwrap_or(0))
    };
    pcs.truncate(usize::try_from(n).unwrap_or(0));
    pcs.into_iter().map(code_location).collect()
}

/// No stack walks off Windows.
#[cfg(not(windows))]
pub fn thread_stack(_tid: u32, _max_frames: usize) -> Vec<String> {
    Vec::new()
}

/// OS ids of every thread of this process (for [`thread_stack`]); empty off Windows.
#[cfg(windows)]
pub fn process_thread_ids() -> Vec<u32> {
    unsafe extern "C" {
        fn hyperion_process_threads(tids: *mut u32, max: u32) -> u32;
    }
    let mut tids = vec![0u32; 1024];
    // SAFETY: `tids` holds `tids.len()` entries.
    let n = unsafe { hyperion_process_threads(tids.as_mut_ptr(), 1024) };
    tids.truncate(usize::try_from(n).unwrap_or(0));
    tids
}

/// Empty off Windows.
#[cfg(not(windows))]
pub fn process_thread_ids() -> Vec<u32> {
    Vec::new()
}

/// OS id of the calling thread (for [`thread_stack`]); 0 off Windows.
#[cfg(windows)]
pub fn current_thread_id() -> u32 {
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
    }
    // SAFETY: no preconditions.
    unsafe { GetCurrentThreadId() }
}

/// 0 off Windows.
#[cfg(not(windows))]
pub fn current_thread_id() -> u32 {
    0
}

/// Re-arms the guard page after a contained stack overflow, or marks the thread unusable.
#[cfg(windows)]
#[cold]
fn restore_stack_guard() {
    unsafe extern "C" {
        /// CRT: recommits the stack guard page below the current stack pointer; 0 on failure.
        fn _resetstkoflw() -> i32;
    }
    // SAFETY: runs after `seh::try_call` returned, so the faulting frames are unwound and this is not
    // inside an exception filter or handler (the documented requirement).
    if unsafe { _resetstkoflw() } == 0 {
        STACK_LOST.set(true);
    }
}

/// `false` once a stack overflow on this thread left it without a guard page; [`call`] then
/// refuses to run plugin code here. Always `true` off Windows (the POSIX guard page stays).
pub fn thread_usable() -> bool {
    #[cfg(windows)]
    {
        !STACK_LOST.get()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// (Re)installs the POSIX fault handler, chaining to the handlers installed now: a crash reporter
/// or plug-in that installed its own handler after ours is chained in turn. Main thread; cheap
/// when ours is still installed (one query per signal). The adapters call it when they
/// instantiate a plug-in; the legacy host also re-checked it every second (a crash reporter
/// installed later replaced the handler), which the application may do as well.
/// `false` when a signal handler could not be installed. Nothing to do on Windows (`true`).
pub fn install() -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        posix::install()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        PROTECTED
    }
}

/// Prepares the calling thread for [`call`]: on POSIX it takes the thread's entry in the shield's
/// thread table and gets an alternate signal stack when it has none, so that a stack overflow
/// inside a guarded call can be contained, and writes every page of the thread's alternate stack
/// once (its own or the one the thread had), so that a fault contained later on the audio thread
/// takes no first-touch page faults there. Not real-time safe (memory mapping and system calls):
/// call it once when an audio or worker thread starts (Rust threads already have the stack, but
/// the entry is still taken on their first guarded call otherwise). `true` when the thread is
/// ready; always `true` on Windows, `false` where [`PROTECTED`] is `false`.
pub fn prepare_thread() -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        posix::prepare_thread()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        PROTECTED
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod posix {
    use core::ffi::c_void;
    use std::any::Any;
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
    use std::sync::Once;

    use super::Fault;

    unsafe extern "C" {
        fn hyp_shield_install() -> i32;
        fn hyp_shield_call(body: unsafe extern "C" fn(*mut c_void), context: *mut c_void) -> u32;
        fn hyp_shield_prepare_thread() -> i32;
    }

    static INSTALL: Once = Once::new();

    pub(super) fn install() -> bool {
        // SAFETY: installs the process-wide fault handler (chaining to the current ones).
        unsafe { hyp_shield_install() == 0 }
    }

    /// The closure, its result and a panic it raised.
    struct Frame<F, R> {
        f: F,
        result: Option<R>,
        panic: Option<Box<dyn Any + Send>>,
    }

    /// Called by the C stub. A panic must not cross the C frame (the thread-local jump point would
    /// be left behind), so it is caught here and resumed after the stub returned.
    unsafe extern "C" fn body<F: FnMut() -> R, R>(context: *mut c_void) {
        // SAFETY: `context` is the `Frame` passed to `hyp_shield_call` below, alive and not
        // otherwise borrowed for the whole call.
        let frame = unsafe { &mut *context.cast::<Frame<F, R>>() };
        match catch_unwind(AssertUnwindSafe(&mut frame.f)) {
            Ok(value) => frame.result = Some(value),
            Err(payload) => frame.panic = Some(payload),
        }
    }

    pub(super) fn call<F: FnMut() -> R, R>(f: F) -> Result<R, Fault> {
        INSTALL.call_once(|| {
            // A failure leaves the previous handlers in place (faults then terminate the process
            // as before).
            install();
        });
        let mut frame = Frame {
            f,
            result: None,
            panic: None,
        };
        // SAFETY: `body` matches the frame's types and the frame outlives the call. A fault jumps
        // over `body` and the plugin frames only (no destructors there, module docs).
        let code = unsafe { hyp_shield_call(body::<F, R>, (&raw mut frame).cast()) };
        if let Some(payload) = frame.panic {
            resume_unwind(payload);
        }
        match frame.result {
            Some(value) if code == 0 => Ok(value),
            _ => Err(Fault { code }),
        }
    }

    pub(super) fn prepare_thread() -> bool {
        // SAFETY: plain call; the stub only touches the calling thread's alternate stack.
        unsafe { hyp_shield_prepare_thread() == 0 }
    }
}

/// Runs `f`, containing hardware faults raised inside it ([`PROTECTED`]). A panic in `f` is
/// passed on unchanged.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[inline]
pub fn call<R>(f: impl FnMut() -> R) -> Result<R, Fault> {
    posix::call(f)
}

/// Runs `f` (unprotected on this platform, see [`PROTECTED`]).
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
#[inline]
pub fn call<R>(mut f: impl FnMut() -> R) -> Result<R, Fault> {
    Ok(f())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passes_values_through() {
        assert_eq!(call(|| 7), Ok(7));
        let mut counter = 0;
        assert_eq!(
            call(|| {
                counter += 1;
                counter
            }),
            Ok(1)
        );
        assert!(prepare_thread());
    }

    #[test]
    fn nested_calls_return_to_their_own_frame() {
        let inner = call(|| call(|| 3).map(|v| v + 1));
        assert_eq!(inner, Ok(Ok(4)));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn panics_pass_through() {
        let caught = std::panic::catch_unwind(|| call(|| panic!("host bug")));
        assert!(caught.is_err());
        assert_eq!(call(|| 5), Ok(5), "the shield still works afterwards");
    }

    /// A C++ exception that plug-in code does not catch (thrown from
    /// `initialize`, for example) is contained like a hardware fault, not turned into a process abort.
    #[cfg(windows)]
    #[test]
    fn contains_cpp_exceptions() {
        unsafe extern "C-unwind" {
            fn hyperion_shield_test_throw();
            fn hyperion_shield_test_throw_std();
        }
        // SAFETY: the C++ helper throws on purpose; the shield is what is tested.
        let result = call(|| unsafe { hyperion_shield_test_throw_std() });
        assert_eq!(result, Err(Fault { code: 0xE06D_7363 }));
        assert_eq!(
            cpp_exception_detail().as_deref(),
            Some(".?AVruntime_error@std@@: shield test")
        );
        for _ in 0..2 {
            // SAFETY: the C++ helper throws on purpose; the shield is what is tested.
            let result = call(|| unsafe { hyperion_shield_test_throw() });
            assert_eq!(result, Err(Fault { code: 0xE06D_7363 }));
        }
        assert_eq!(cpp_exception_detail().as_deref(), Some(".H"));
        assert_eq!(Fault { code: 0xE06D_7363 }.name(), "C++ exception");
        assert_eq!(call(|| 3), Ok(3));
    }

    #[cfg(windows)]
    #[test]
    fn contains_raised_exceptions() {
        unsafe extern "system" {
            fn RaiseException(code: u32, flags: u32, count: u32, arguments: *const usize);
        }
        for code in [0xC000_0005u32, 0xC000_0094, 0xC000_001D] {
            // SAFETY: raising a structured exception inside the shield is the point of the test.
            let result = call(|| unsafe { RaiseException(code, 0, 0, core::ptr::null()) });
            assert_eq!(result, Err(Fault { code }));
        }
        assert_eq!(Fault { code: 0xC000_0005 }.name(), "access violation");
        assert_eq!(
            Fault { code: 0xC000_0005 }.to_string(),
            "access violation (0xC0000005)"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn contains_fault_signals() {
        unsafe extern "C" {
            fn raise(signal: i32) -> i32;
        }
        assert!(install(), "installing again is harmless");
        for code in [
            signal::SEGV,
            signal::BUS,
            signal::ILL,
            signal::FPE,
            signal::TRAP,
        ] {
            // SAFETY: raising a fault signal inside the shield is the point of the test.
            let result = call(|| unsafe { raise(code as i32) });
            assert_eq!(result, Err(Fault { code }));
        }
        // A real invalid read, twice on one thread.
        for _ in 0..2 {
            // SAFETY: deliberately reads an unmapped address inside the shield.
            let result = call(|| unsafe {
                core::ptr::read_volatile(core::ptr::without_provenance::<u8>(16))
            });
            assert_eq!(result, Err(Fault { code: signal::SEGV }));
        }
        assert_eq!(call(|| 9), Ok(9));
        assert_eq!(
            Fault { code: signal::SEGV }.to_string(),
            "segmentation fault (signal 11)"
        );
        assert_eq!(
            Fault {
                code: STACK_OVERFLOW
            }
            .to_string(),
            "stack overflow (0xC00000FD)"
        );
    }
}
