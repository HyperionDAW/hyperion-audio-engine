//! CLAP presets: the module's preset-discovery providers list them, the plugin's
//! `clap_plugin_preset_load` loads them.
//!
//! Discovery follows the CLAP protocol: every provider of the module's preset-discovery factory
//! declares file types and locations to an indexer; the host then asks the provider for the
//! metadata of each location, crawling directory locations for files of the declared types.
//! Only presets that name this plugin (or name no plugin) are kept, in the order the providers
//! report them.
//!
//! Discovery is module code that may crawl thousands of files, so it never runs on the caller's
//! thread: [`request`] answers from the lists known in this process or remembered on disk, and
//! otherwise queues the discovery on one low-priority background thread and returns nothing
//! until it is done. Only a worker process that needs
//! the list at once discovers inline ([`set_blocking`]).

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, mpsc};

use clack_extensions::preset_discovery::prelude::*;
use clack_extensions::preset_discovery::provider::Provider;
use clack_host::prelude::{HostError, HostInfo, PluginEntry};

use crate::legacy::clap_preset_cache::{self, CachedPreset, ClapPresetCache};

/// Files read from one directory location at most (a misconfigured location must not stall the
/// control thread for long).
const MAX_FILES: usize = 10_000;
/// Directory depth crawled below a location.
const MAX_DEPTH: usize = 16;

/// Where a preset lives, as the plugin's `preset_load` expects it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PresetLocation {
    /// Inside the plugin module.
    Plugin,
    /// A file (UTF-8 path).
    File(CString),
}

impl PresetLocation {
    /// From a location the plugin reported.
    pub(crate) fn of(location: Location<'_>) -> Self {
        match location {
            Location::Plugin => Self::Plugin,
            Location::File { path } => Self::File(path.to_owned()),
        }
    }

    /// The borrowed form for `preset_load`.
    pub(crate) fn as_location(&self) -> Location<'_> {
        match self {
            Self::Plugin => Location::Plugin,
            Self::File(path) => Location::File { path },
        }
    }
}

/// One preset of this plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Preset {
    /// Display name.
    pub name: String,
    /// Location for `preset_load`.
    pub location: PresetLocation,
    /// Key inside the location (several presets in one location).
    pub load_key: Option<CString>,
}

impl Preset {
    /// `true` when `location` / `key` (reported by the plugin's `loaded`) name this preset.
    pub(crate) fn is(&self, location: &PresetLocation, key: Option<&CStr>) -> bool {
        self.location == *location && self.load_key.as_deref() == key
    }
}

impl Preset {
    /// The form remembered on disk ([`crate::legacy::clap_preset_cache`]).
    pub(crate) fn to_cached(&self) -> CachedPreset {
        let text = |c: &CStr| c.to_string_lossy().into_owned();
        let (kind, location) = match &self.location {
            PresetLocation::Plugin => (clap_preset_cache::KIND_PLUGIN, String::new()),
            PresetLocation::File(path) => (clap_preset_cache::KIND_FILE, text(path)),
        };
        CachedPreset {
            name: self.name.clone(),
            kind,
            location,
            load_key: self.load_key.as_deref().map(text).unwrap_or_default(),
        }
    }

    /// From a remembered entry; `None` for an unknown location kind or text with a NUL.
    pub(crate) fn from_cached(cached: &CachedPreset) -> Option<Self> {
        let location = match cached.kind {
            clap_preset_cache::KIND_PLUGIN => PresetLocation::Plugin,
            clap_preset_cache::KIND_FILE => {
                PresetLocation::File(CString::new(cached.location.as_str()).ok()?)
            }
            _ => return None,
        };
        let load_key = if cached.load_key.is_empty() {
            None
        } else {
            Some(CString::new(cached.load_key.as_str()).ok()?)
        };
        Some(Self {
            name: cached.name.clone(),
            location,
            load_key,
        })
    }
}

/// The remembered list of `plugin_id` of the module at `module`, if `cache` has a current one.
pub(crate) fn read_cached(
    cache: &ClapPresetCache,
    module: &Path,
    plugin_id: &str,
) -> Option<Vec<Preset>> {
    let list = cache.read(&module.to_string_lossy(), plugin_id)?;
    Some(list.iter().filter_map(Preset::from_cached).collect())
}

/// Remembers a discovered list; a failed write only costs the next discovery.
pub(crate) fn write_cached(
    cache: &ClapPresetCache,
    module: &Path,
    plugin_id: &str,
    presets: &[Preset],
) {
    let list: Vec<CachedPreset> = presets.iter().map(Preset::to_cached).collect();
    let _ = cache.write(&module.to_string_lossy(), plugin_id, &list);
}

/// Called once when a queued discovery is done (on the discovery thread).
pub(crate) type Notify = Box<dyn FnOnce() + Send>;

/// One queued discovery.
struct Job {
    key: String,
    entry: PluginEntry,
    module: PathBuf,
    plugin_id: String,
    cache: Option<ClapPresetCache>,
}

/// The lists of this process, keyed by `<module path>|<plugin id>`.
#[derive(Default)]
struct Store {
    lists: HashMap<String, Arc<Vec<Preset>>>,
    /// Discoveries in flight and who waits for them.
    pending: HashMap<String, Vec<Notify>>,
    /// The discovery thread's queue, once started.
    jobs: Option<mpsc::Sender<Job>>,
    /// The discovery thread; joined by [`shutdown`].
    thread: Option<std::thread::JoinHandle<()>>,
}

static STORE: LazyLock<Mutex<Store>> = LazyLock::new(Mutex::default);
static BLOCKING: AtomicBool = AtomicBool::new(false);
/// Set by [`shutdown`] while it waits: the discovery thread drops the jobs still queued.
static STOPPING: AtomicBool = AtomicBool::new(false);

fn store() -> MutexGuard<'static, Store> {
    STORE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn key_of(module: &Path, plugin_id: &str) -> String {
    format!("{}|{plugin_id}", module.to_string_lossy())
}

/// Makes [`request`] discover inline instead of in the background (worker processes).
pub(crate) fn set_blocking(blocking: bool) {
    BLOCKING.store(blocking, Ordering::Release);
}

/// Forgets the list of `plugin_id` known in this process (not the one on disk).
pub(crate) fn forget(module: &Path, plugin_id: &str) {
    store().lists.remove(&key_of(module, plugin_id));
}

/// The presets of `plugin_id` if they are known (in this process or remembered in `cache`).
/// Otherwise `None`: a discovery is queued on the background thread (or already in flight) and
/// `notify` runs on that thread when it is done; ask again then. Never runs module code on the
/// calling thread, except in a process that called [`set_blocking`].
pub(crate) fn request(
    entry: &PluginEntry,
    module: &Path,
    plugin_id: &str,
    cache: Option<&ClapPresetCache>,
    notify: Option<Notify>,
) -> Option<Arc<Vec<Preset>>> {
    let key = key_of(module, plugin_id);
    {
        let mut store = store();
        if let Some(list) = store.lists.get(&key) {
            return Some(Arc::clone(list));
        }
        if let Some(waiting) = store.pending.get_mut(&key) {
            waiting.extend(notify);
            return None;
        }
    }
    // A remembered list is a small file: read right away, so a program chosen in the browser
    // applies to a fresh instance.
    if let Some(cache) = cache
        && let Some(list) = read_cached(cache, module, plugin_id)
    {
        return Some(remember(key, list));
    }
    let job = Job {
        key,
        entry: entry.clone(),
        module: module.to_path_buf(),
        plugin_id: plugin_id.to_owned(),
        cache: cache.cloned(),
    };
    if BLOCKING.load(Ordering::Acquire) {
        let list = build(&job);
        return Some(remember(job.key, list));
    }
    let mut store = store();
    if let Some(list) = store.lists.get(&job.key) {
        return Some(Arc::clone(list));
    }
    let key = job.key.clone();
    store.pending.entry(key.clone()).or_default().extend(notify);
    let queued = match &store.jobs {
        Some(jobs) => jobs.send(job).is_ok(),
        None => match start_thread() {
            Some((jobs, thread)) => {
                let queued = jobs.send(job).is_ok();
                store.jobs = Some(jobs);
                store.thread = Some(thread);
                queued
            }
            None => false,
        },
    };
    if !queued {
        // No discovery thread (the system refused one): no presets rather than a stall.
        store.pending.remove(&key);
        let empty = Arc::new(Vec::new());
        store.lists.insert(key, Arc::clone(&empty));
        return Some(empty);
    }
    None
}

fn remember(key: String, list: Vec<Preset>) -> Arc<Vec<Preset>> {
    let list = Arc::new(list);
    store().lists.insert(key, Arc::clone(&list));
    list
}

/// Remembered list, or a discovery inside the crash shield that is then remembered on disk. A
/// discovery that faults gives no presets and is not written.
fn build(job: &Job) -> Vec<Preset> {
    if let Some(cache) = &job.cache
        && let Some(list) = read_cached(cache, &job.module, &job.plugin_id)
    {
        return list;
    }
    let Some(host) = super::instance::host_info() else {
        return Vec::new();
    };
    if !crate::shield::thread_usable() {
        return Vec::new();
    }
    match crate::shield::call(|| discover(&job.entry, &job.plugin_id, &host)) {
        Ok(list) => {
            if let Some(cache) = &job.cache {
                write_cached(cache, &job.module, &job.plugin_id, &list);
            }
            list
        }
        Err(_) => Vec::new(),
    }
}

/// Starts the discovery thread: one job at a time, below normal priority.
fn start_thread() -> Option<(mpsc::Sender<Job>, std::thread::JoinHandle<()>)> {
    let (jobs, queue) = mpsc::channel::<Job>();
    std::thread::Builder::new()
        .name("Hyperion CLAP presets".to_owned())
        .spawn(move || {
            lower_thread_priority();
            crate::shield::prepare_thread();
            for job in queue {
                if STOPPING.load(Ordering::Acquire) {
                    // [`shutdown`]: what is still queued goes without running module code.
                    store().pending.remove(&job.key);
                    continue;
                }
                let list = Arc::new(build(&job));
                let waiting = {
                    let mut store = store();
                    store.lists.insert(job.key.clone(), list);
                    store.pending.remove(&job.key).unwrap_or_default()
                };
                // The module stays loaded for as long as its instances hold the entry.
                drop(job);
                for notify in waiting {
                    notify();
                }
            }
        })
        .ok()
        .map(|thread| (jobs, thread))
}

/// Ends the discovery thread after the discovery it is in and waits for it (application exit).
/// Discoveries still queued are dropped; a later request starts a new thread.
pub fn shutdown() {
    let (jobs, thread) = {
        let mut store = store();
        (store.jobs.take(), store.thread.take())
    };
    let Some(thread) = thread else {
        return;
    };
    STOPPING.store(true, Ordering::Release);
    // Closing the queue ends the thread's loop once the jobs still buffered are dropped.
    drop(jobs);
    let _ = thread.join();
    STOPPING.store(false, Ordering::Release);
}

#[cfg(windows)]
fn lower_thread_priority() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST,
    };
    // SAFETY: the pseudo handle of the current thread is always valid.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST) };
}

/// Thread priorities below normal need privileges or scheduling classes on the other platforms;
/// the thread runs at the default priority there.
#[cfg(not(windows))]
fn lower_thread_priority() {}

/// What a provider declares during `init`.
#[derive(Default)]
struct Indexer {
    /// Lower-case file extensions; `None` accepts every file.
    extensions: Vec<Option<String>>,
    locations: Vec<DeclaredLocation>,
}

enum DeclaredLocation {
    Plugin,
    Path(PathBuf),
}

impl IndexerImpl for Indexer {
    fn declare_filetype(&mut self, file_type: FileType<'_>) -> Result<(), HostError> {
        self.extensions.push(
            file_type
                .file_extension
                .map(|e| e.to_string_lossy().to_lowercase())
                .filter(|e| !e.is_empty()),
        );
        Ok(())
    }

    fn declare_location(&mut self, location: LocationInfo<'_>) -> Result<(), HostError> {
        self.locations.push(match location.location {
            Location::Plugin => DeclaredLocation::Plugin,
            Location::File { path } => {
                DeclaredLocation::Path(PathBuf::from(path.to_string_lossy().into_owned()))
            }
        });
        Ok(())
    }

    fn declare_soundpack(&mut self, _soundpack: Soundpack<'_>) -> Result<(), HostError> {
        Ok(())
    }
}

/// A preset being described (between two `begin_preset` calls).
struct Open {
    name: Option<String>,
    load_key: Option<CString>,
    plugin_ids: usize,
    matches: bool,
}

/// Collects the presets of one location.
struct Receiver<'a> {
    plugin_id: &'a str,
    location: PresetLocation,
    /// Name used when the plugin gives none (file stem or provider order).
    fallback: String,
    open: Option<Open>,
    presets: &'a mut Vec<Preset>,
}

impl Receiver<'_> {
    fn close(&mut self) {
        let Some(open) = self.open.take() else {
            return;
        };
        if open.matches || open.plugin_ids == 0 {
            let name = open.name.unwrap_or_else(|| self.fallback.clone());
            self.presets.push(Preset {
                name,
                location: self.location.clone(),
                load_key: open.load_key,
            });
        }
    }
}

impl MetadataReceiverImpl for Receiver<'_> {
    fn on_error(&mut self, _error_code: i32, _error_message: Option<&CStr>) {}

    fn begin_preset(
        &mut self,
        name: Option<&CStr>,
        load_key: Option<&CStr>,
    ) -> Result<(), HostError> {
        self.close();
        self.open = Some(Open {
            name: name
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|n| !n.is_empty()),
            load_key: load_key.map(CStr::to_owned),
            plugin_ids: 0,
            matches: false,
        });
        Ok(())
    }

    fn add_plugin_id(&mut self, plugin_id: UniversalPluginId<'_>) {
        if let Some(open) = &mut self.open {
            open.plugin_ids += 1;
            if plugin_id.abi == c"clap" && plugin_id.id.to_str() == Ok(self.plugin_id) {
                open.matches = true;
            }
        }
    }

    fn set_soundpack_id(&mut self, _soundpack_id: &CStr) {}
    fn set_flags(&mut self, _flags: Flags) {}
    fn add_creator(&mut self, _creator: &CStr) {}
    fn set_description(&mut self, _description: &CStr) {}
    fn set_timestamps(&mut self, _creation: Option<Timestamp>, _modification: Option<Timestamp>) {}
    fn add_feature(&mut self, _feature: &CStr) {}
    fn add_extra_info(&mut self, _key: &CStr, _value: &CStr) {}
}

/// `true` when `path` has one of the declared extensions (or any are accepted).
fn accepted(path: &Path, extensions: &[Option<String>]) -> bool {
    if extensions.is_empty() || extensions.iter().any(Option::is_none) {
        return true;
    }
    let Some(ext) = path.extension().map(|e| e.to_string_lossy().to_lowercase()) else {
        return false;
    };
    extensions.iter().flatten().any(|e| *e == ext)
}

/// Preset files of a file or directory location, in path order.
fn files(root: &Path, extensions: &[Option<String>]) -> Vec<PathBuf> {
    if root.is_file() {
        return vec![root.to_owned()];
    }
    let mut out = Vec::new();
    let mut dirs = vec![(root.to_owned(), 0usize)];
    while let Some((dir, depth)) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                if depth < MAX_DEPTH {
                    dirs.push((path, depth + 1));
                }
            } else if accepted(&path, extensions) {
                out.push(path);
                if out.len() >= MAX_FILES {
                    return out;
                }
            }
        }
    }
    out.sort();
    out
}

/// The presets of `plugin_id` from every preset-discovery provider of `entry` (the
/// background thread that crawls presets, inside the crash shield: providers are plugin code).
pub(crate) fn discover(entry: &PluginEntry, plugin_id: &str, host: &HostInfo) -> Vec<Preset> {
    let mut presets = Vec::new();
    let Some(factory) = entry.get_factory::<PresetDiscoveryFactory<'_>>() else {
        return presets;
    };
    for descriptor in factory.provider_descriptors() {
        let Some(id) = descriptor.id() else {
            continue;
        };
        let Ok(mut provider) = Provider::instantiate(Indexer::default(), entry, id, host) else {
            continue;
        };
        let extensions = provider.indexer().extensions.clone();
        let locations = core::mem::take(&mut provider.indexer_mut().locations);
        for location in locations {
            match location {
                DeclaredLocation::Plugin => {
                    let fallback = format!("Preset {}", presets.len() + 1);
                    read(
                        &mut provider,
                        plugin_id,
                        PresetLocation::Plugin,
                        fallback,
                        &mut presets,
                    );
                }
                DeclaredLocation::Path(root) => {
                    for file in files(&root, &extensions) {
                        let Ok(path) = CString::new(file.to_string_lossy().into_owned()) else {
                            continue;
                        };
                        let stem = file
                            .file_stem()
                            .map_or_else(String::new, |s| s.to_string_lossy().into_owned());
                        read(
                            &mut provider,
                            plugin_id,
                            PresetLocation::File(path),
                            stem,
                            &mut presets,
                        );
                    }
                }
            }
        }
    }
    presets
}

/// Collects the presets the provider reports for one location.
fn read(
    provider: &mut Provider<Indexer>,
    plugin_id: &str,
    location: PresetLocation,
    fallback: String,
    presets: &mut Vec<Preset>,
) {
    let mut receiver = Receiver {
        plugin_id,
        location: location.clone(),
        fallback,
        open: None,
        presets,
    };
    provider.get_metadata(location.as_location(), &mut receiver);
    receiver.close();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions_filter_files() {
        let ext = vec![Some("hclpreset".to_owned())];
        assert!(accepted(Path::new("a/B.HCLPRESET"), &ext));
        assert!(!accepted(Path::new("a/b.txt"), &ext));
        assert!(!accepted(Path::new("a/b"), &ext));
        assert!(accepted(Path::new("a/b.txt"), &[]));
        assert!(accepted(
            Path::new("a/b.txt"),
            &[Some("x".to_owned()), None]
        ));
    }

    #[test]
    fn presets_for_other_plugins_are_dropped() {
        let mut presets = Vec::new();
        let mut receiver = Receiver {
            plugin_id: "me",
            location: PresetLocation::Plugin,
            fallback: "Fallback".to_owned(),
            open: None,
            presets: &mut presets,
        };
        receiver.begin_preset(Some(c"Mine"), Some(c"1")).unwrap();
        receiver.add_plugin_id(UniversalPluginId {
            abi: c"clap",
            id: c"other",
        });
        receiver.add_plugin_id(UniversalPluginId {
            abi: c"clap",
            id: c"me",
        });
        receiver.begin_preset(Some(c"Theirs"), None).unwrap();
        receiver.add_plugin_id(UniversalPluginId {
            abi: c"clap",
            id: c"other",
        });
        receiver.begin_preset(Some(c"Vst3 Me"), None).unwrap();
        receiver.add_plugin_id(UniversalPluginId {
            abi: c"vst3",
            id: c"me",
        });
        receiver.begin_preset(None, None).unwrap();
        receiver.close();
        let names: Vec<&str> = presets.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["Mine", "Fallback"]);
        assert!(presets[0].is(&PresetLocation::Plugin, Some(c"1")));
        assert!(!presets[0].is(&PresetLocation::Plugin, None));
    }
}
