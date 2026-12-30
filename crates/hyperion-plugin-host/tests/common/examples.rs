//! Where the built example targets the integration tests load lie: the test plug-ins
//! (`hyperion_test_vst3`, `hyperion_test_vst3_v1`, `hyperion_test_vst3_split`,
//! `hyperion_test_vst3_ara`, `hyperion_test_clap`, `hyperion_test_clap_window`) and the worker executables (`scan_worker`, `sandbox_worker`).
//!
//! Cargo copies a built example to `<target dir>/<profile>/examples/` under its plain name. The
//! test binary itself runs from `<build dir>/<profile>/deps/`; the two folders are the same only
//! while no separate build directory is configured (with a custom
//! target dir `<test exe>/../examples` holds only hashed intermediates). The lookup
//! tries, in order: `HYPERION_TEST_EXAMPLES_DIR`, `<CARGO_TARGET_DIR or workspace target>/
//! <profile>/examples`, `<test exe>/../../examples`.
//!
//! A missing example fails the test with the folders it looked in and the build command: a
//! skipped test would turn a missing build into green coverage.

use std::path::{Path, PathBuf};

/// The command that builds every example the tests use (the sandbox worker needs the feature).
pub const BUILD: &str = "build them first with `cargo build -p \
                         hyperion-plugin-host --features sandbox --examples` (`cargo test` does \
                         not build them)";

/// The folders that may hold the built examples, best first.
pub fn folders() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(dir) = std::env::var_os("HYPERION_TEST_EXAMPLES_DIR") {
        out.push(PathBuf::from(dir));
    }
    let exe = std::env::current_exe().unwrap_or_default();
    // `<dir>/<profile>/deps/<test>.exe`.
    let profile_dir = exe.parent().and_then(Path::parent);
    let profile = profile_dir
        .and_then(Path::file_name)
        .map_or_else(|| "debug".into(), |p| p.to_os_string());
    let target = std::env::var_os("CARGO_TARGET_DIR").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"),
        PathBuf::from,
    );
    out.push(target.join(&profile).join("examples"));
    if let Some(dir) = profile_dir {
        out.push(dir.join("examples"));
    }
    out
}

/// The built example file `file_name` (with its prefix and suffix).
///
/// # Panics
/// When no folder holds it: the message names the folders and the build command.
pub fn file(file_name: &str) -> PathBuf {
    let folders = folders();
    if let Some(found) = folders
        .iter()
        .map(|dir| dir.join(file_name))
        .find(|p| p.is_file())
    {
        return found;
    }
    let looked: Vec<String> = folders.iter().map(|d| d.display().to_string()).collect();
    panic!(
        "test example {file_name} not built (looked in {}); {BUILD}",
        looked.join(", ")
    );
}

/// The built test plug-in library `name` (`hyperion_test_clap` → `hyperion_test_clap.dll`).
pub fn library(name: &str) -> PathBuf {
    file(&format!(
        "{}{name}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ))
}

/// The built example executable `name` (`sandbox_worker` → `sandbox_worker.exe`).
pub fn executable(name: &str) -> PathBuf {
    file(&format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

/// The folder that holds the built test plug-in `name` (for tests that scan a folder).
pub fn folder_of(name: &str) -> PathBuf {
    library(name)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
}
