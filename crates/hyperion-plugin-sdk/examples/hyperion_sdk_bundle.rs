//! Writes a VST3 bundle for built modules of any platform:
//!
//! ```text
//! hyperion_sdk_bundle <module file> <out dir> <name> [version] [options]
//!   --add <module file>   another platform or processor of the same plug-in (repeatable)
//!   --id <identifier>     macOS bundle identifier, for example com.example.my-gain
//!   --info <module file>  read the classes for moduleinfo.json from this module
//! ```
//!
//! The classes are read by loading a module, so one of the files must be built for this computer;
//! without one the bundle is written without `moduleinfo.json`, which hosts accept.

#[path = "common/bundle.rs"]
mod module;

use std::fmt::Display;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use hyperion_plugin_sdk::bundle::{Bundle, Platform};

const USAGE: &str = "usage: hyperion_sdk_bundle <module file> <out dir> <name> [version] \
                     [--add <module file>]... [--id <identifier>] [--info <module file>]";

#[derive(Default)]
struct Args {
    positional: Vec<String>,
    add: Vec<String>,
    id: Option<String>,
    info: Option<String>,
}

fn parse(mut args: impl Iterator<Item = String>) -> Option<Args> {
    let mut out = Args::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--add" => out.add.push(args.next()?),
            "--id" => out.id = Some(args.next()?),
            "--info" => out.info = Some(args.next()?),
            option if option.starts_with("--") => return None,
            _ => out.positional.push(arg),
        }
    }
    (3..=4).contains(&out.positional.len()).then_some(out)
}

/// Whether the module is for the system of this computer. (One for another processor of the same
/// system still fails to load, with a message.)
fn is_native(file: &str) -> bool {
    let here = if cfg!(target_os = "windows") {
        "win"
    } else if cfg!(target_os = "macos") {
        "MacOS"
    } else {
        "linux"
    };
    std::fs::read(file)
        .ok()
        .and_then(|bytes| Platform::of(&bytes).ok())
        .is_some_and(|p| p.folder().ends_with(here))
}

fn note(text: impl Display) {
    let _ = writeln!(std::io::stderr(), "hyperion_sdk_bundle: {text}");
}

fn run(args: &Args) -> Result<PathBuf, String> {
    let [file, out, name, rest @ ..] = args.positional.as_slice() else {
        return Err(USAGE.to_owned());
    };
    let version = rest.first().map_or("1.0.0", String::as_str);
    let mut bundle = Bundle::new(name, version).map_err(|e| e.to_string())?;
    if let Some(id) = &args.id {
        bundle = bundle.identifier(id);
    }
    let files: Vec<&String> = std::iter::once(file).chain(&args.add).collect();
    for file in &files {
        bundle = bundle
            .binary_file(file)
            .map_err(|e| format!("{file}: {e}"))?;
    }
    let source = args
        .info
        .as_ref()
        .or_else(|| files.iter().copied().find(|f| is_native(f)));
    match source.map(|f| module::read_module(Path::new(f), name, version)) {
        Some(Ok(record)) => bundle = bundle.module_info(record),
        Some(Err(e)) if args.info.is_some() => return Err(e),
        Some(Err(e)) => note(format!("no moduleinfo.json, the module does not load: {e}")),
        None => note("no moduleinfo.json: none of the modules is for this computer"),
    }
    bundle.write(out).map_err(|e| e.to_string())
}

fn main() -> ExitCode {
    let Some(args) = parse(std::env::args().skip(1)) else {
        let _ = writeln!(std::io::stderr(), "{USAGE}");
        return ExitCode::from(2);
    };
    match run(&args) {
        Ok(path) => {
            let _ = writeln!(std::io::stdout(), "{}", path.display());
            ExitCode::SUCCESS
        }
        Err(e) => {
            note(e);
            ExitCode::FAILURE
        }
    }
}
