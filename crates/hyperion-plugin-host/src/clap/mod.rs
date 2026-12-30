//! CLAP hosting through `clack-host`.
//!
//! Module loading, instances, host callbacks, activation and the extension wrappers come from
//! `clack-host`/`clack-extensions`; the real-time path calls the plugin's `process` with
//! host-owned `clap_process` structures and fixed-capacity event lists (no allocation per block).
//! Behaviour follows the legacy HyperION CLAP host: activation block size at least 32 frames,
//! lazy `start_processing`, note dialect choice, latency clamp, `HYPERION_CLAP_PARAMS` state
//! fallback for plugins without the state extension, host identity `HyperION`.

mod ara;
mod controller;
mod editor;
mod events;
mod format;
mod host;
mod instance;
pub mod meta;
mod params;
#[cfg(any(target_os = "linux", test))]
mod posix_fd;
mod presets;
mod processor;
mod session;

use std::path::PathBuf;
use std::sync::RwLock;

pub use ara::ClapAraFactory;
pub use controller::ClapController;
pub use editor::ClapEditor;
pub use format::{ClapFormat, ClapPluginInfo};
pub use processor::ClapProcessor;
pub use session::release_session_entries;

/// Environment variable that hands the preset cache folder to a sandbox process.
pub const PRESET_CACHE_ENV: &str = "HYPERION_CLAP_PRESET_CACHE";

static PRESET_CACHE_FOLDER: RwLock<Option<PathBuf>> = RwLock::new(None);

/// Sets the folder where discovered preset lists are remembered
/// ([`crate::legacy::clap_preset_cache`]; `<plug-in database>/ClapPresets` of the application's
/// own profile), for every instance created afterwards by [`ClapFormat`]'s
/// `PluginFormat::instantiate`, including sandboxed ones. `None` (the default) discovers once
/// per plug-in and process without remembering. Call once at startup, before plug-ins load.
pub fn set_preset_cache_folder(folder: Option<PathBuf>) {
    *PRESET_CACHE_FOLDER
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = folder;
}

/// The folder set by [`set_preset_cache_folder`].
pub fn preset_cache_folder() -> Option<PathBuf> {
    PRESET_CACHE_FOLDER
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Ends the background preset discovery thread and waits for it; see
/// [`crate::hosting::shutdown_background_threads`].
pub fn shutdown_preset_discovery() {
    presets::shutdown();
}

/// Makes preset discovery run inline, on the thread that asks for the program list, instead of
/// in the background. Only for worker processes that need the list at once and have no UI to
/// stall (the generator sound worker); the application never sets it.
pub fn set_blocking_preset_discovery(blocking: bool) {
    presets::set_blocking(blocking);
}

/// Forgets the preset list of one plug-in, in this process and in the folder set by
/// [`set_preset_cache_folder`], so the next instance discovers again ("rescan presets").
/// Instances that already have the list keep it.
pub fn forget_preset_list(module: &std::path::Path, plugin_id: &str) -> std::io::Result<()> {
    presets::forget(module, plugin_id);
    if let Some(folder) = preset_cache_folder() {
        crate::legacy::ClapPresetCache::new(folder).forget(&module.to_string_lossy(), plugin_id)?;
    }
    Ok(())
}
