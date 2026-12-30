//! Out-of-process plugin scanner. The application starts one process per
//! candidate file:
//!
//! ```text
//! hyperion-plugin-scanner --plugin-scan-worker --plugin=<path> --format=<VST3|CLAP> --output=<xml>
//! ```
//!
//! The worker loads the plugin, writes its legacy catalogue entries (`HYPERION_PLUGIN_SCAN` root
//! with `PLUGIN` children) and exits with `0`, `42` (missing arguments) or `43` (no loadable
//! plugin type). A plugin that crashes or hangs takes down only this process; the application side
//! (`hyperion_plugin_host::scan::IsolatedScanner`) applies the watchdog and quarantine rules.
//!
//! The same executable runs the generator sound worker
//! (`--generator-sound-worker [--verify-audio | --capture] --input=<xml> --output=<xml>`,
//! `hyperion_plugin_host::generator`), which catalogues and checks instrument sounds for the
//! song generator in its own process.

use std::io::Write as _;
use std::process::ExitCode;

use hyperion_plugin_host::generator;
use hyperion_plugin_host::scan::{WORKER_FLAG, run_worker};

/// Exit code for an invocation without the worker flag.
const EXIT_USAGE: u8 = 2;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.iter().any(|a| a == generator::WORKER_FLAG) {
        let code = generator::worker::run_worker(args);
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    if !args.iter().any(|a| a == WORKER_FLAG) {
        let _ = writeln!(
            std::io::stderr(),
            "usage: hyperion-plugin-scanner {WORKER_FLAG} --plugin=<path> --format=<VST3|CLAP> --output=<xml>"
        );
        return ExitCode::from(EXIT_USAGE);
    }
    ExitCode::from(u8::try_from(run_worker(args)).unwrap_or(1))
}
