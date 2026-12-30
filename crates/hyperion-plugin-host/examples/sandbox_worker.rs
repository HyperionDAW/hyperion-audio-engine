//! Sandbox process for the out-of-process hosting tests and benchmark: the entry point
//! the application will embed, built next to the fixture plugins.
#![allow(
    clippy::print_stdout,
    reason = "says what it is where there is no sandbox"
)]

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    windows::main()
}

#[cfg(not(windows))]
fn main() {
    println!("sandbox_worker: Windows only");
}

#[cfg(windows)]
mod windows {
    use std::process::ExitCode;

    use hyperion_plugin_host::sandbox::{SANDBOX_FLAG, run_sandbox};

    pub(super) fn main() -> ExitCode {
        if !std::env::args_os().skip(1).any(|a| a == SANDBOX_FLAG) {
            return ExitCode::from(2);
        }
        ExitCode::from(u8::try_from(run_sandbox()).unwrap_or(1))
    }
}
