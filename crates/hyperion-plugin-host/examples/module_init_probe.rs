//! How long one VST3 module's load takes (library load and entry point) under a chosen thread
//! and process setup (developer tool).
//!
//! `module_init_probe <module path> [--com none|sta|mta|ole] [--dpi] [--cwd <folder>]`
//! loads the module once in this process and prints the load steps. Each variant runs in a fresh
//! process, so the caller compares them run by run:
//! - `--com`: the COM setup of the loading thread before the load (`ole` is what a window event
//!   loop with drag and drop sets up on the application's UI thread; `none` is the sandbox
//!   worker's main thread).
//! - `--dpi`: per-monitor DPI awareness (version 2) for the process, as the application window
//!   sets it.
//! - `--cwd`: working directory during the load.
//!
//! Runs third-party code, so it is never part of the test suite.
#![allow(
    clippy::print_stdout,
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "developer tool: prints results, fails loudly"
)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use hyperion_plugin_host::Vst3Format;

#[cfg(windows)]
mod setup {
    use core::ffi::c_void;

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(reserved: *const c_void, flags: u32) -> i32;
        fn OleInitialize(reserved: *const c_void) -> i32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetProcessDpiAwarenessContext(context: isize) -> i32;
    }

    const COINIT_MULTITHREADED: u32 = 0;
    const COINIT_APARTMENTTHREADED: u32 = 2;
    /// `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`.
    const PER_MONITOR_V2: isize = -4;

    /// Sets up COM on this thread; returns the HRESULT.
    pub fn com(kind: &str) -> Option<i32> {
        // SAFETY: plain Win32 calls with a null reserved pointer, on this thread, before any
        // plug-in code runs; the apartment is left for process exit to tear down.
        unsafe {
            match kind {
                "sta" => Some(CoInitializeEx(core::ptr::null(), COINIT_APARTMENTTHREADED)),
                "mta" => Some(CoInitializeEx(core::ptr::null(), COINIT_MULTITHREADED)),
                "ole" => Some(OleInitialize(core::ptr::null())),
                _ => None,
            }
        }
    }

    /// Makes the process per-monitor DPI aware (v2); returns `true` on success.
    pub fn dpi() -> bool {
        // SAFETY: a process-wide setting changed before any window exists; no pointers.
        unsafe { SetProcessDpiAwarenessContext(PER_MONITOR_V2) != 0 }
    }
}

#[cfg(not(windows))]
mod setup {
    pub fn com(_: &str) -> Option<i32> {
        None
    }
    pub fn dpi() -> bool {
        false
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let value = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let Some(path) = args.first().map(PathBuf::from) else {
        println!(
            "usage: module_init_probe <module> [--com none|sta|mta|ole] [--dpi] [--cwd <dir>]"
        );
        return ExitCode::from(2);
    };
    let com = value("--com").unwrap_or_else(|| "none".to_owned());
    let dpi = args.iter().any(|a| a == "--dpi");
    if let Some(dir) = value("--cwd") {
        std::env::set_current_dir(&dir).unwrap();
    }
    // SAFETY: single-threaded start, before any other thread reads the environment.
    unsafe { std::env::set_var("HYPERION_LOAD_TIMING", "1") };
    let com_result = setup::com(&com);
    let dpi_result = dpi && setup::dpi();
    println!(
        "variant com={com} ({com_result:?}) dpi={dpi_result} cwd={}",
        std::env::current_dir().unwrap().display()
    );
    let began = Instant::now();
    let format = Vst3Format::new();
    let listed = format.classes(&path);
    let total = began.elapsed();
    let steps = hyperion_plugin_host::load_timing::take();
    println!(
        "load {:.1} ms, {}; steps: {}",
        total.as_secs_f64() * 1000.0,
        match &listed {
            Ok((_, classes)) => format!("{} classes", classes.len()),
            Err(e) => format!("failed: {e}"),
        },
        hyperion_plugin_host::load_timing::format(&steps)
    );
    // Leave without unloading: the module exit is not what is measured.
    std::mem::forget(format);
    ExitCode::SUCCESS
}
