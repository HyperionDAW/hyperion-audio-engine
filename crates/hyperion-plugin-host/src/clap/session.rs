//! CLAP modules kept loaded for the session, as VST3 modules are
//! ([`crate::vst3::module::release_session_modules`]): once a plug-in of a module was
//! instantiated, the module's entry is not ended (`deinit`) and its library not unloaded when the
//! last instance goes. Some plug-ins leave threads running for a while after their last instance,
//! and unloading the library under them ends the process (seen with a VST3 plug-in; a
//! CLAP plug-in can do the same). The entries end at shutdown, under the crash
//! shield; the libraries stay mapped until the process ends.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use clack_host::prelude::PluginEntry;

/// The entries kept for the session, with their module paths.
static SESSION: Mutex<Vec<(PathBuf, PluginEntry)>> = Mutex::new(Vec::new());

fn session() -> MutexGuard<'static, Vec<(PathBuf, PluginEntry)>> {
    SESSION.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keeps the entry of the module at `path` until [`release_session_entries`], and its library
/// mapped until the process ends (main thread, after an instance was created).
pub(crate) fn keep(path: &Path, entry: &PluginEntry) {
    let mut kept = session();
    if kept.iter().any(|(p, _)| p == path) {
        return;
    }
    // One more load of the same library raises its load count, and that load is never undone:
    // the library stays mapped after the entry ends.
    // SAFETY: the library is already loaded (the entry came from it), so loading it again only
    // raises its count; its initialisers do not run a second time.
    if let Ok(pin) = unsafe { libloading::Library::new(path) } {
        core::mem::forget(pin);
    }
    kept.push((path.to_path_buf(), entry.clone()));
}

/// Ends the entries kept for the session (`deinit`, main thread, at shutdown, after the plug-in
/// instances are gone). Each runs under the crash shield. After a fault the remaining entries are
/// left alone: the module cache of `clack-host` ends an entry while it holds its lock, and a
/// contained fault there leaves that lock held, so no further entry can end (nothing loads after
/// shutdown). Returns how many entries did not end cleanly: the one that faulted and those left
/// after it.
///
/// The preset discovery thread is ended and joined first: a discovery queued when an instance
/// was created holds its own reference to the entry, and while it does, dropping the kept one
/// here would not end the module (its `deinit` would run later, on that thread).
pub fn release_session_entries() -> usize {
    super::presets::shutdown();
    let kept = std::mem::take(&mut *session());
    let mut kept = kept.into_iter();
    for (path, entry) in kept.by_ref() {
        let _inside = crate::crash_marker::inside(crate::PluginFormatKind::Clap, &path, "");
        let mut entry = Some(entry);
        if crate::shield::call(|| drop(entry.take())).is_err() {
            let mut left = 1;
            for (_, rest) in kept {
                core::mem::forget(rest);
                left += 1;
            }
            return left;
        }
    }
    0
}
