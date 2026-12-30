//! Scan worker used by the isolated-scanner integration tests: the same entry points as the
//! `hyperion-plugin-scanner` executable (plug-in scan and generator sound workers), built next
//! to the fixture plugins.

use std::process::ExitCode;

use hyperion_plugin_host::generator;
use hyperion_plugin_host::scan::{WORKER_FLAG, run_worker};

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.iter().any(|a| a == generator::WORKER_FLAG) {
        let code = generator::worker::run_worker(args);
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    if !args.iter().any(|a| a == WORKER_FLAG) {
        return ExitCode::from(2);
    }
    ExitCode::from(u8::try_from(run_worker(args)).unwrap_or(1))
}
