//! Builds the crash shield's native half (see `src/shield.rs`): `native/shield_posix.c` on Linux
//! and macOS, `native/shield_windows.c` (plus the C++ test thrower) on Windows.

fn main() {
    println!("cargo::rerun-if-changed=native/shield_posix.c");
    println!("cargo::rerun-if-changed=native/shield_windows.c");
    println!("cargo::rerun-if-changed=native/stack_windows.c");
    println!("cargo::rerun-if-changed=native/shield_windows_throw.cpp");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if os == "windows" {
        let native = std::env::var_os("CARGO_MANIFEST_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_default()
            .join("native");
        cc::Build::new()
            .file(native.join("shield_windows.c"))
            .file(native.join("stack_windows.c"))
            .warnings(true)
            .compile("hyperion_shield_windows");
        cc::Build::new()
            .cpp(true)
            .file(native.join("shield_windows_throw.cpp"))
            .flag_if_supported("/EHsc")
            .compile("hyperion_shield_windows_throw");
    }
    if os == "linux" || os == "macos" {
        // `cc` probes the compiler (`<cc> --version`) in the current directory, which is the crate
        // directory, and some drivers leave a file behind there (`zig cc --version` for a macOS
        // target writes an empty `a.o`). Run everything from `OUT_DIR` so strays land in `target/`.
        let source = std::env::var_os("CARGO_MANIFEST_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_default()
            .join("native/shield_posix.c");
        if let Some(out) = std::env::var_os("OUT_DIR") {
            // A failure only means the probe keeps running where it always did.
            let _ = std::env::set_current_dir(out);
        }
        let built = cc::Build::new()
            .file(source)
            .warnings(true)
            .try_compile("hyperion_shield_posix");
        if let Err(error) = built {
            // Cross `cargo check` / `cargo clippy` from a machine without a C compiler for the
            // target (the Windows development machine checking the macOS and Linux paths) only
            // needs the Rust side; anything that links fails later on the missing shield symbols.
            let cross = std::env::var("HOST").ok() != std::env::var("TARGET").ok();
            assert!(cross, "building native/shield_posix.c failed: {error}");
            println!(
                "cargo::warning=native/shield_posix.c not built ({error}); check-only cross build"
            );
        }
    }
}
