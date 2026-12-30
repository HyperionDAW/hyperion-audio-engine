//! The font folders opened ahead of the first plug-in editor (Windows).
//!
//! An editor drawn with DirectWrite or GDI+ makes the system read its font collection when it
//! is attached, on the main thread. The first open of each font file since the virus scanner
//! last forgot its verdicts (a restart, new definitions) waits for a scan: 6.5 s for the 1,078
//! files of one `C:\Windows\Fonts`, 0.15 s once scanned. [`start`]
//! opens them once per run on a thread of its own, so the main thread finds them scanned.
//! Nothing is read, and no font is loaded into the process.
//!
//! Elsewhere [`start`] does nothing: no such wait is known on macOS and Linux.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long [`busy`] may say yes: an editor waits for the fonts at most this long.
const LONGEST_WAIT: Duration = Duration::from_secs(20);

static STARTED: OnceLock<Instant> = OnceLock::new();
static ENDED: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(false);
static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
/// Milliseconds the pass took, for the load timing line.
static TOOK_MS: AtomicU64 = AtomicU64::new(0);

/// Starts the pass, once per run; later calls do nothing. Any thread; returns at once.
pub fn start() {
    let folders = folders();
    if folders.is_empty() {
        return;
    }
    let mut first = false;
    let began = *STARTED.get_or_init(|| {
        first = true;
        Instant::now()
    });
    if !first {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("hyperion-fonts-ahead".into())
        .spawn(move || {
            for folder in &folders {
                open_each(folder, &STOP);
            }
            let ms = u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX);
            TOOK_MS.store(ms, Ordering::Release);
            ENDED.store(true, Ordering::Release);
        });
    match spawned {
        Ok(handle) => {
            *THREAD.lock().unwrap_or_else(PoisonError::into_inner) = Some(handle);
        }
        Err(_) => ENDED.store(true, Ordering::Release),
    }
}

/// The pass goes on (and for no longer than 20 s): an editor opened now would wait for it on
/// the main thread. Cheap enough for every frame.
#[must_use]
pub fn busy() -> bool {
    !ENDED.load(Ordering::Acquire)
        && STARTED
            .get()
            .is_some_and(|began| began.elapsed() < LONGEST_WAIT)
}

/// How long the pass took, once it ended.
#[must_use]
pub fn took() -> Option<Duration> {
    (ENDED.load(Ordering::Acquire) && STARTED.get().is_some())
        .then(|| Duration::from_millis(TOOK_MS.load(Ordering::Acquire)))
}

/// Stops a pass still running and joins its thread (application exit): it ends after the file
/// it is at.
pub fn stop() {
    STOP.store(true, Ordering::Release);
    let thread = THREAD.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(thread) = thread {
        let _ = thread.join();
    }
}

/// The font folders of the system and of the user.
fn folders() -> Vec<PathBuf> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let below = |variable: &str, rest: &str| {
        std::env::var_os(variable)
            .filter(|v| !v.is_empty())
            .map(|v| PathBuf::from(v).join(rest))
    };
    below("WINDIR", "Fonts")
        .into_iter()
        .chain(below("LOCALAPPDATA", r"Microsoft\Windows\Fonts"))
        .collect()
}

/// Opens and closes every file of `folder` (not of folders in it); returns how many opened.
fn open_each(folder: &Path, stop: &AtomicBool) -> usize {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return 0;
    };
    entries
        .flatten()
        .take_while(|_| !stop.load(Ordering::Acquire))
        .filter(|entry| std::fs::File::open(entry.path()).is_ok())
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_file_is_opened_until_it_is_told_to_stop() {
        let dir = std::env::temp_dir().join(format!("hyperion-fonts-ahead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..5 {
            std::fs::write(dir.join(format!("{i}.ttf")), "font").unwrap();
        }
        assert_eq!(open_each(&dir, &AtomicBool::new(false)), 5);
        assert_eq!(open_each(&dir, &AtomicBool::new(true)), 0);
        assert_eq!(open_each(&dir.join("none"), &AtomicBool::new(false)), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
