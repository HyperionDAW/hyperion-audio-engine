//! Remembers on disk which audio driver is being opened right now, so that a driver that takes
//! the whole program down while it opens is not opened again by itself at the next start.
//!
//! No backend of this crate loads driver code into the process; the marker is for your own
//! [`AudioBackend`](crate::AudioBackend) that does. When such a driver crashes, nothing of the
//! program runs any more: the only thing that can tell the next start about it is something
//! written *before* the driver was called. The marker is that: a small text file with one driver name per
//! line, written right before an open and removed when the open ended, well or badly.
//!
//! * A name found in the file at start-up is an open that never ended ([`OpenMarker::unfinished`]):
//!   the program died, was killed, or the driver never returned.
//! * [`crate::manager::DeviceManager`] does not open such a driver on its own; it opens Windows
//!   audio and says so. The saved choice is kept.
//! * When the user picks the driver again it is opened (and marked) like any other; an open that
//!   ends clears its name.
//!
//! A host can also hand over a [`DriverShield`], which contains a fault inside a driver call. A
//! contained fault keeps the name in the file: the driver did crash, the program just survived it.
//!
//! Nothing here runs on an audio thread: opens happen on a driver's control thread.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::events::lock;

/// Runs one call into a driver and contains a fault in it: `Err` holds a short description of the
/// fault. The call may own nothing that needs dropping, because a contained fault skips it.
///
/// Handed in by the program: the implementation (structured exception handling) lives with the
/// plug-in host, which this crate does not depend on.
pub type DriverShield = fn(&mut dyn FnMut()) -> Result<(), String>;

/// What the program provides against broken drivers. The default provides nothing: no file is
/// written and driver calls are plain calls.
#[derive(Debug, Clone, Default)]
pub struct DriverSafety {
    /// The marker of drivers being opened.
    pub marker: OpenMarker,
    /// Contains faults inside driver calls.
    pub shield: Option<DriverShield>,
}

/// The marker file (see the [module docs](self)). Clones share the same file and state; the
/// default has no file and never reports a driver.
#[derive(Debug, Clone, Default)]
pub struct OpenMarker(Option<Arc<Inner>>);

#[derive(Debug)]
struct Inner {
    file: PathBuf,
    /// Drivers whose open did not end: found in the file at start-up, or contained in this run.
    unfinished: Mutex<BTreeSet<String>>,
}

impl OpenMarker {
    /// Reads what an earlier run left in `file`. A missing file means that every open ended.
    pub fn new(file: impl Into<PathBuf>) -> Self {
        let file = file.into();
        let unfinished = Mutex::new(read(&file));
        Self(Some(Arc::new(Inner { file, unfinished })))
    }

    /// Whether the last open of `driver` never ended.
    pub fn unfinished(&self, driver: &str) -> bool {
        self.0
            .as_ref()
            .is_some_and(|inner| lock(&inner.unfinished).contains(&line(driver)))
    }

    /// Writes `driver` to the file. Call it right before the first call into the driver and keep
    /// the guard until the open ended.
    #[must_use = "dropping the guard takes the name out of the file again"]
    pub fn begin(&self, driver: &str) -> Opening {
        let driver = line(driver);
        if let Some(inner) = &self.0 {
            let _state = lock(&inner.unfinished);
            let mut names = read(&inner.file);
            if names.insert(driver.clone()) {
                write(&inner.file, &names);
            }
        }
        Opening {
            inner: self.0.clone(),
            driver,
            crashed: false,
        }
    }
}

/// One open in progress. Dropping it takes the name out of the file: the open ended.
#[derive(Debug)]
pub struct Opening {
    inner: Option<Arc<Inner>>,
    driver: String,
    crashed: bool,
}

impl Opening {
    /// The open ended with a contained fault: the name stays in the file.
    pub fn crashed(mut self) {
        self.crashed = true;
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        let Some(inner) = &self.inner else { return };
        let mut unfinished = lock(&inner.unfinished);
        if self.crashed {
            unfinished.insert(core::mem::take(&mut self.driver));
            return;
        }
        unfinished.remove(&self.driver);
        // Read again rather than kept in memory: another running HyperION may have its own line.
        let mut names = read(&inner.file);
        if names.remove(&self.driver) {
            write(&inner.file, &names);
        }
    }
}

/// A driver name as one line of the file.
fn line(driver: &str) -> String {
    driver.replace(char::is_control, " ").trim().to_owned()
}

fn read(file: &Path) -> BTreeSet<String> {
    let Ok(bytes) = fs::read(file) else {
        return BTreeSet::new();
    };
    String::from_utf8_lossy(&bytes)
        .lines()
        .map(line)
        .filter(|name| !name.is_empty())
        .collect()
}

/// Best effort: without a writable settings folder the drivers open as before, unmarked.
fn write(file: &Path, names: &BTreeSet<String>) {
    if names.is_empty() {
        let _ = fs::remove_file(file);
        return;
    }
    if let Some(folder) = file.parent() {
        let _ = fs::create_dir_all(folder);
    }
    let mut text = String::new();
    for name in names {
        text.push_str(name);
        text.push('\n');
    }
    // Flushed to the disk: an audio driver can also take Windows down with it.
    let _ = fs::File::create(file).and_then(|mut out| {
        out.write_all(text.as_bytes())?;
        out.sync_all()
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "hyperion-open-marker-{name}-{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            Self(path)
        }

        fn file(&self) -> PathBuf {
            self.0.join("Settings").join("driver_opening.txt")
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn an_open_that_ends_leaves_nothing_behind() {
        let folder = Folder::new("ends");
        let marker = OpenMarker::new(folder.file());
        let opening = marker.begin("Fake Interface");
        assert_eq!(
            fs::read_to_string(folder.file()).unwrap(),
            "Fake Interface\n"
        );
        // While it is being opened it is not a driver that failed.
        assert!(!marker.unfinished("Fake Interface"));
        drop(opening);
        assert!(!folder.file().exists());
        assert!(!OpenMarker::new(folder.file()).unfinished("Fake Interface"));
    }

    #[test]
    fn an_open_that_never_ends_is_known_to_the_next_start() {
        let folder = Folder::new("never");
        core::mem::forget(OpenMarker::new(folder.file()).begin("Défaut Größe\r\nv2"));
        let next = OpenMarker::new(folder.file());
        assert!(next.unfinished("Défaut Größe\r\nv2"));
        assert!(!next.unfinished("Another"));
        // Another driver's open does not clear it; its own does.
        drop(next.begin("Another"));
        assert!(OpenMarker::new(folder.file()).unfinished("Défaut Größe\r\nv2"));
        drop(next.begin("Défaut Größe\r\nv2"));
        assert!(!next.unfinished("Défaut Größe\r\nv2"));
        assert!(!folder.file().exists());
    }

    #[test]
    fn a_contained_fault_counts_in_this_run_and_in_the_next() {
        let folder = Folder::new("contained");
        let marker = OpenMarker::new(folder.file());
        marker.begin("Broken").crashed();
        assert!(marker.unfinished("Broken"));
        assert!(OpenMarker::new(folder.file()).unfinished("Broken"));
    }

    #[test]
    fn without_a_file_nothing_is_marked() {
        let marker = OpenMarker::default();
        marker.begin("Broken").crashed();
        assert!(!marker.unfinished("Broken"));
    }
}
