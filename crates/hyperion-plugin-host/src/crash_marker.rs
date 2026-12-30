//! The "crashed in this plug-in" marker: a fault the crash shield cannot contain (a fault on one of
//! the plug-in's own threads, a fast-fail, heap corruption, `abort`) ends the process with no
//! chance to record which plug-in did it. So before each risky in-process call into a plug-in
//! (module load and exit, instance creation and teardown, editor open, state load) the plug-in is
//! written to [`CRASH_MARKER_FILE`], and taken off again when the call returns. A marker found at
//! the next start ([`take_previous`]) names the plug-ins that were inside such a call when the
//! process ended: the application records them as crashed
//! ([`crate::hosting::HostingPolicy::note_previous_crashes`]), so they run sandboxed from then on,
//! and tells the user.
//!
//! Off until the application names a folder ([`set_folder`]); sandbox and scan processes leave
//! it off. Main thread only in practice (the risky calls are main-thread calls); never on the
//! audio thread (file writes).

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::PluginFormatKind;
use crate::hosting::SandboxRule;

/// File name of the marker inside the folder given to [`set_folder`] (the user's `Settings`).
pub const CRASH_MARKER_FILE: &str = "plugin_crash_marker.json";

struct State {
    folder: Option<PathBuf>,
    /// The calls in progress, innermost last, each with its id and start.
    inside: Vec<(u64, SandboxRule, Instant)>,
    next: u64,
}

static STATE: Mutex<State> = Mutex::new(State {
    folder: None,
    inside: Vec::new(),
    next: 0,
});

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Turns the marker on, in `folder` (`None`: off). Call at start-up, after [`take_previous`].
pub fn set_folder(folder: Option<PathBuf>) {
    state().folder = folder;
}

/// Reads and removes the marker the previous run left in `folder`: the plug-ins (an empty name:
/// the whole module) that were inside a risky call when that run ended. Empty when the run ended
/// normally.
pub fn take_previous(folder: &Path) -> Vec<SandboxRule> {
    let file = folder.join(CRASH_MARKER_FILE);
    let Ok(text) = std::fs::read_to_string(&file) else {
        return Vec::new();
    };
    let _ = std::fs::remove_file(&file);
    serde_json::from_str::<serde_json::Value>(&text)
        .map(|value| crate::hosting::rule_list(&value, "inside"))
        .unwrap_or_default()
}

/// Writes the calls in progress, or removes the file when there is none.
fn write(state: &State) {
    let Some(folder) = &state.folder else {
        return;
    };
    let file = folder.join(CRASH_MARKER_FILE);
    if state.inside.is_empty() {
        let _ = std::fs::remove_file(file);
        return;
    }
    let rules: Vec<SandboxRule> = state.inside.iter().map(|(_, r, _)| r.clone()).collect();
    let value = serde_json::json!({
        "version": 1,
        "inside": crate::hosting::rule_json(&rules),
    });
    // A plain write: the process only ends after it returns, and a run that ends during the write
    // itself leaves text that does not parse (no marker).
    let _ = std::fs::write(file, value.to_string());
}

/// A risky call in progress; dropping it takes the plug-in off the marker.
#[must_use = "the marker is cleared when the guard is dropped"]
#[derive(Debug)]
pub struct Inside {
    id: Option<u64>,
}

impl Drop for Inside {
    fn drop(&mut self) {
        let Some(id) = self.id else {
            return;
        };
        let mut state = state();
        state.inside.retain(|(i, _, _)| *i != id);
        write(&state);
    }
}

/// Marks a risky call into the plug-in `name` of the module at `path` (an empty name: a call into
/// the module itself) until the returned guard drops. Does nothing while the marker is off.
pub fn inside(format: PluginFormatKind, path: &Path, name: &str) -> Inside {
    let mut state = state();
    if state.folder.is_none() {
        return Inside { id: None };
    }
    let id = state.next;
    state.next += 1;
    state.inside.push((
        id,
        SandboxRule {
            format,
            path: path.to_string_lossy().into_owned(),
            name: name.trim().to_owned(),
        },
        Instant::now(),
    ));
    write(&state);
    Inside { id: Some(id) }
}

/// The plug-in call in progress that started first, and how long it has run: for a watchdog
/// thread of the application, which tells the user when a plug-in keeps the main thread waiting
/// (a hang). A plug-in that never returns stays on the marker, so it runs sandboxed after the
/// next start ([`take_previous`]) whether the user waits or ends the application. `None` when
/// no marked call is in progress or the marker is off. Any thread; takes a short lock.
pub fn longest_call() -> Option<(SandboxRule, Duration)> {
    let state = state();
    state
        .inside
        .iter()
        .min_by_key(|(_, _, started)| *started)
        .map(|(_, rule, started)| (rule.clone(), started.elapsed()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]

    use super::*;

    /// The marker is process-wide; tests that turn it on run one at a time.
    static SERIAL: Mutex<()> = Mutex::new(());

    fn folder(test: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("hyperion-crash-marker")
            .join(test)
            .join(std::process::id().to_string());
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_finished_call_leaves_no_marker_and_an_unfinished_one_names_the_plug_in() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let dir = folder("finished");
        set_folder(Some(dir.clone()));
        {
            let _module = inside(PluginFormatKind::Vst3, Path::new("C:/A.vst3"), "");
            let _editor = inside(PluginFormatKind::Vst3, Path::new("C:/A.vst3"), "A Synth");
            assert!(dir.join(CRASH_MARKER_FILE).is_file());
            // The watchdog sees the outer call: it started first.
            let (rule, _) = longest_call().unwrap();
            assert_eq!(rule.name, "");
        }
        assert!(longest_call().is_none(), "no call in progress");
        assert!(
            !dir.join(CRASH_MARKER_FILE).exists(),
            "cleared after the calls"
        );
        assert!(take_previous(&dir).is_empty());

        // A run that ends inside the call: the guard never drops.
        core::mem::forget(inside(
            PluginFormatKind::Clap,
            Path::new("C:/B.clap"),
            "B Delay",
        ));
        set_folder(None);
        let found = take_previous(&dir);
        assert_eq!(
            found,
            vec![SandboxRule {
                format: PluginFormatKind::Clap,
                path: "C:/B.clap".into(),
                name: "B Delay".into(),
            }]
        );
        assert!(!dir.join(CRASH_MARKER_FILE).exists(), "taken once");
        state().inside.clear();
    }

    #[test]
    fn the_marker_is_off_without_a_folder() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        set_folder(None);
        let guard = inside(PluginFormatKind::Vst3, Path::new("C:/A.vst3"), "A");
        assert!(guard.id.is_none());
    }
}
