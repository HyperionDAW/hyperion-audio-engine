//! A plug-in's own program list read without opening it in the application: the Browser lists a plug-in's programs under its presets, and
//! for a plug-in never loaded in a session it has them read in a child process.
//!
//! [`extract`] starts the generator sound worker in its `--programs` mode
//! ([`crate::generator::worker`]) with the Instrument Sounds scan's 60 s deadline, so a crashing
//! or hanging plug-in cannot take the application down, and keeps the names in the preset
//! library's program cache (`<root>/_Programs/<key>.json`). A plug-in that lists one program or
//! none is cached as an empty list, so "read, nothing in it" ([`programs_known`] true, no names)
//! is told apart from "never read".
//!
//! [`extract`] blocks for up to a minute: call it from a worker thread, one plug-in at a time.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use super::CatalogueEntry;
use super::known_plugins::atomic_replace_text;
use super::preset_library::PresetLibrary;
use crate::generator::child::{CATALOGUE_TIMEOUT, ChildExit, run_child, unique_stem};
use crate::generator::{PROGRAMS_FLAG, Sound, WORKER_FLAG, catalogue};

/// How often the worker is polled.
const POLL: Duration = Duration::from_millis(25);

/// How an [`extract`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractOutcome {
    /// This many program names were read and cached.
    Read(usize),
    /// The plug-in lists one program or none; cached as known and empty.
    Empty,
    /// The worker could not start, failed, crashed, timed out or was cancelled; nothing cached.
    Failed,
}

/// `true` when the program cache holds a list for `plugin` (read in a session or by
/// [`extract`]; it may be empty).
pub fn programs_known(library: &PresetLibrary, plugin: &CatalogueEntry) -> bool {
    library.programs_file(plugin).is_file()
}

/// Reads `plugin`'s program names in a `worker` process (the application's executable, started
/// with [`WORKER_FLAG`] `--programs`) and caches them in `library`. `cancelled` is polled while
/// the worker runs and ends it. Blocks for up to [`CATALOGUE_TIMEOUT`].
pub fn extract(
    worker: &Path,
    plugin: &CatalogueEntry,
    library: &PresetLibrary,
    cancelled: &dyn Fn() -> bool,
) -> ExtractOutcome {
    extract_with(worker, plugin, library, &std::env::temp_dir(), cancelled)
}

/// [`extract`] with the folder that holds the worker's input and output files.
pub fn extract_with(
    worker: &Path,
    plugin: &CatalogueEntry,
    library: &PresetLibrary,
    temp_dir: &Path,
    cancelled: &dyn Fn() -> bool,
) -> ExtractOutcome {
    let stem = unique_stem();
    let input = temp_dir.join(format!("hyperion-programs-{stem}.xml"));
    let output = temp_dir.join(format!("hyperion-programs-{stem}.txt"));
    let _cleanup = Cleanup([input.clone(), output.clone()]);
    let seed = Sound::discovery_seed(plugin.clone());
    if catalogue::write(&input, core::slice::from_ref(&seed), None).is_err() {
        return ExtractOutcome::Failed;
    }
    let args = [
        OsString::from(WORKER_FLAG),
        OsString::from(PROGRAMS_FLAG),
        path_arg("--input=", &input),
        path_arg("--output=", &output),
    ];
    if run_child(worker, &args, CATALOGUE_TIMEOUT, POLL, cancelled) != ChildExit::Exited(Some(0)) {
        return ExtractOutcome::Failed;
    }
    let Ok(text) = std::fs::read_to_string(&output) else {
        return ExtractOutcome::Failed;
    };
    let names: Vec<String> = text.lines().map(str::to_owned).collect();
    remember(library, plugin, &names)
}

/// Caches `names` for `plugin`: through [`PresetLibrary::remember_programs`] when there is more
/// than one, as an empty list otherwise.
fn remember(library: &PresetLibrary, plugin: &CatalogueEntry, names: &[String]) -> ExtractOutcome {
    if names.len() > 1 {
        return match library.remember_programs(plugin, names) {
            // `false`: the same list was already cached.
            Ok(_) => ExtractOutcome::Read(names.len().min(super::preset_library::MAX_PROGRAMS)),
            Err(_) => ExtractOutcome::Failed,
        };
    }
    let file = library.programs_file(plugin);
    if file.is_file() {
        // Already known (a session's list wins over an empty extract).
        return ExtractOutcome::Empty;
    }
    if let Some(folder) = file.parent()
        && std::fs::create_dir_all(folder).is_err()
    {
        return ExtractOutcome::Failed;
    }
    match atomic_replace_text(&file, "[]", false) {
        Ok(()) => ExtractOutcome::Empty,
        Err(_) => ExtractOutcome::Failed,
    }
}

fn path_arg(flag: &str, path: &Path) -> OsString {
    let mut arg = OsString::from(flag);
    arg.push(path.as_os_str());
    arg
}

/// Deletes its files when dropped.
struct Cleanup([std::path::PathBuf; 2]);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin() -> CatalogueEntry {
        CatalogueEntry {
            name: "Synth".to_owned(),
            format: "VST3".to_owned(),
            location: "C:/x/Synth.vst3".to_owned(),
            ..CatalogueEntry::default()
        }
    }

    fn library(name: &str) -> (std::path::PathBuf, PresetLibrary) {
        let dir = std::env::temp_dir()
            .join("hyperion-legacy-programs")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let library = PresetLibrary::new(&dir);
        (dir, library)
    }

    #[test]
    fn names_are_cached_and_known() {
        let (_dir, library) = library("names");
        let plugin = plugin();
        assert!(!programs_known(&library, &plugin));
        let names = vec!["Init".to_owned(), "Bass 1".to_owned(), "Pad".to_owned()];
        assert_eq!(remember(&library, &plugin, &names), ExtractOutcome::Read(3));
        assert!(programs_known(&library, &plugin));
        assert_eq!(library.cached_programs(&plugin), names);
    }

    #[test]
    fn one_program_or_none_is_known_and_empty() {
        let (_dir, library) = library("one");
        let plugin = plugin();
        assert_eq!(
            remember(&library, &plugin, &["Default".to_owned()]),
            ExtractOutcome::Empty
        );
        assert!(programs_known(&library, &plugin));
        assert!(library.cached_programs(&plugin).is_empty());
    }

    #[test]
    fn an_empty_extract_keeps_a_list_read_in_a_session() {
        let (_dir, library) = library("session");
        let plugin = plugin();
        let names = vec!["A".to_owned(), "B".to_owned()];
        library.remember_programs(&plugin, &names).unwrap();
        assert_eq!(remember(&library, &plugin, &[]), ExtractOutcome::Empty);
        assert_eq!(library.cached_programs(&plugin), names);
    }

    #[test]
    fn a_missing_worker_fails_without_caching() {
        let (dir, library) = library("missing");
        let plugin = plugin();
        let outcome = extract_with(
            &dir.join("no-such-worker.exe"),
            &plugin,
            &library,
            &dir,
            &|| false,
        );
        assert_eq!(outcome, ExtractOutcome::Failed);
        assert!(!programs_known(&library, &plugin));
    }
}
