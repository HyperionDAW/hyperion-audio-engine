//! How long a plug-in that is loading may hang before the host gives up on it.
//!
//! A big sampler reads its library after it was created, after its state or a preset came back
//! and after a program change, and may hold its audio call, its window thread or a call of the
//! host for many seconds meanwhile. The limits here follow the rule the application's own
//! hang note uses for a call on its main thread, so a
//! plug-in gets the same patience in the sandbox as in the process: [`LOAD_HANG_BASE`], plus one
//! second per [`BYTES_PER_EXTRA_SECOND`] of its module (at most [`SIZE_EXTRA_CEILING`]), at least
//! [`SLOW_CREATION_FACTOR`] times a slow creation known for it, never more than
//! [`LOAD_HANG_CEILING`].

use std::path::{Path, PathBuf};
use std::time::Duration;

/// The limit of a hang while a plug-in loads, for a small module that never loaded slowly.
pub const LOAD_HANG_BASE: Duration = Duration::from_secs(30);
/// One second more per this many bytes of the module on disk.
pub const BYTES_PER_EXTRA_SECOND: u64 = 8 * 1024 * 1024;
/// The most a big module adds.
pub const SIZE_EXTRA_CEILING: Duration = Duration::from_secs(90);
/// A plug-in gets at least this many times the slow creation known for it.
pub const SLOW_CREATION_FACTOR: u32 = 3;
/// No hang is waited for longer than this.
pub const LOAD_HANG_CEILING: Duration = Duration::from_secs(180);
/// Files looked at when a bundle folder is measured (a bundle with more is measured in part).
const SIZE_WALK_FILES: usize = 4096;

/// What a loading plug-in is allowed ([`Self::limit`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadLimits {
    /// The limit of a small module ([`LOAD_HANG_BASE`]); also how long a load window stays open
    /// at least.
    pub base: Duration,
    /// The most any plug-in gets ([`LOAD_HANG_CEILING`]).
    pub ceiling: Duration,
    /// The list of slow creations ([`crate::hosting::slow_creations_file`]), when there is one.
    pub slow_creations_file: Option<PathBuf>,
}

impl Default for LoadLimits {
    fn default() -> Self {
        Self {
            base: LOAD_HANG_BASE,
            ceiling: LOAD_HANG_CEILING,
            slow_creations_file: None,
        }
    }
}

impl LoadLimits {
    /// The limit of a module of `module_bytes` whose slowest known creation took
    /// `slow_creation`.
    #[must_use]
    pub fn limit(&self, module_bytes: u64, slow_creation: Option<Duration>) -> Duration {
        let extra =
            Duration::from_secs(module_bytes / BYTES_PER_EXTRA_SECOND).min(SIZE_EXTRA_CEILING);
        let history = slow_creation.map_or(Duration::ZERO, |took| {
            took.saturating_mul(SLOW_CREATION_FACTOR)
        });
        (self.base + extra).max(history).min(self.ceiling)
    }

    /// [`Self::limit`] of the module at `module`, measured on disk (its size and the slow
    /// creation recorded for it); `opened_in` is how long the plug-in took to open just now.
    /// Reads files: never on the audio thread or the application's UI thread.
    #[must_use]
    pub fn limit_of(&self, module: &Path, opened_in: Duration) -> Duration {
        let recorded = self
            .slow_creations_file
            .as_deref()
            .and_then(|file| crate::hosting::recorded_creation(file, module));
        self.limit(module_bytes(module), recorded.max(Some(opened_in)))
    }
}

/// The size on disk of the module at `path`: the file, or the files of a bundle folder (at most
/// [`SIZE_WALK_FILES`] entries of it). 0 when it cannot be read.
#[must_use]
pub fn module_bytes(path: &Path) -> u64 {
    let Ok(meta) = std::fs::metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    let mut total = 0_u64;
    let mut seen = 0_usize;
    let mut folders = vec![path.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen > SIZE_WALK_FILES {
                return total;
            }
            // The entry's own data: a link inside a bundle is not followed.
            match entry.metadata() {
                Ok(meta) if meta.is_dir() => folders.push(entry.path()),
                Ok(meta) => total = total.saturating_add(meta.len()),
                Err(_) => {}
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    const MIB: u64 = 1024 * 1024;

    /// The numbers of the application's hang note while a project loads.
    #[test]
    fn the_limit_grows_with_the_module_and_its_history_up_to_the_ceiling() {
        let limits = LoadLimits::default();
        let secs = Duration::from_secs;
        assert_eq!(limits.limit(0, None), secs(30));
        assert_eq!(limits.limit(7 * MIB, None), secs(30));
        assert_eq!(limits.limit(80 * MIB, None), secs(40));
        assert_eq!(limits.limit(80 * MIB, Some(secs(5))), secs(40));
        assert_eq!(limits.limit(80 * MIB, Some(secs(24))), secs(72));
        assert_eq!(limits.limit(4096 * MIB, None), secs(120));
        assert_eq!(limits.limit(0, Some(secs(340))), secs(180));
        assert_eq!(limits.limit(0, Some(Duration::MAX)), secs(180));
    }

    #[test]
    fn a_module_is_measured_as_a_file_or_a_bundle_and_its_record_is_read() {
        let dir = std::env::temp_dir().join(format!("hyp-load-limits-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bundle = dir.join("Big.vst3");
        std::fs::create_dir_all(bundle.join("Contents/x86_64-win")).unwrap();
        std::fs::write(bundle.join("Contents/x86_64-win/Big.vst3"), [0u8; 1000]).unwrap();
        std::fs::write(bundle.join("Contents/moduleinfo.json"), [0u8; 24]).unwrap();
        assert_eq!(module_bytes(&bundle), 1024);
        assert_eq!(module_bytes(&bundle.join("Contents/moduleinfo.json")), 24);
        assert_eq!(module_bytes(&dir.join("missing.vst3")), 0);

        let list = dir.join(crate::hosting::SLOW_CREATIONS_FILE);
        let secs = Duration::from_secs;
        crate::hosting::record_slow_creation(&list, &bundle, secs(20)).unwrap();
        let limits = LoadLimits {
            slow_creations_file: Some(list),
            ..LoadLimits::default()
        };
        assert_eq!(limits.limit_of(&bundle, secs(1)), secs(60), "recorded");
        assert_eq!(limits.limit_of(&bundle, secs(25)), secs(75), "just seen");
        let other = dir.join("Other.vst3");
        assert_eq!(limits.limit_of(&other, secs(1)), secs(30), "not listed");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
