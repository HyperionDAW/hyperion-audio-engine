//! Finds the example modules for the tests.

use std::path::{Path, PathBuf};

/// A built example module: in the target folder, or next to the test program.
pub fn module_named(name: &str) -> PathBuf {
    let file = format!(
        "{}{name}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let exe = std::env::current_exe().unwrap_or_default();
    let profile_dir = exe.parent().and_then(Path::parent);
    let profile = profile_dir
        .and_then(Path::file_name)
        .map_or_else(|| "debug".into(), |p| p.to_os_string());
    let target = std::env::var_os("CARGO_TARGET_DIR").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"),
        PathBuf::from,
    );
    let mut folders: Vec<PathBuf> = std::env::var_os("HYPERION_TEST_EXAMPLES_DIR")
        .map(PathBuf::from)
        .into_iter()
        .collect();
    folders.push(target.join(&profile).join("examples"));
    folders.extend(profile_dir.map(|d| d.join("examples")));
    folders
        .iter()
        .map(|d| d.join(&file))
        .find(|p| p.is_file())
        .unwrap_or_else(|| {
            panic!(
                "{file} not built (looked in {folders:?}); build it with `cargo build \
             -p hyperion-plugin-sdk --examples`"
            )
        })
}
