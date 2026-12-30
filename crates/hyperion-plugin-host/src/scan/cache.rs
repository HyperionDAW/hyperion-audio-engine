//! Results of earlier scans, so that a file that has not changed is not loaded again.
//!
//! An entry is keyed by the candidate path (ASCII case ignored), its format, and the size and
//! modification time of the file the plug-in code lives in (for a `.vst3` bundle the library
//! inside it, not the folder). Valid results are kept with their types. A failure is kept as
//! its reason only ([`ScanCache::failure`]): the file is scanned again next time, except a
//! file that timed out in its last, long attempt, which is left alone until it changes or the
//! user asks for a full rescan (nine such files cost 27 minutes of every scan of the
//! installation this was measured on). A file that needed the long watchdog in its last scan
//! is marked (`long`, [`ScanCache::needs_long`]); when it has to be scanned again (changed, or
//! a full rescan) it starts with the long watchdog. The module load time the scan worker
//! measured is kept too (`loadMs`, [`ScanCache::load_time`]): files that load slowly open in
//! the sandbox ([`crate::hosting::SLOW_LOAD_SANDBOX`]). Quarantine stays the catalogue's business; the reason
//! kept here is what a later scan can show for a quarantined file.
//!
//! The legacy scanner had no such stamp: it skipped every file that already had a catalogue
//! entry unless "Rescan Verified" was on, so an
//! updated plug-in kept its old entry until a full rescan.
//!
//! ```text
//! <HYPERION_SCAN_CACHE version="1">
//!   <FILE path="..." format="VST3" size="123" modified="1700000000000" probed="0">
//!     <PLUGIN .../>
//!   </FILE>
//!   <FILE path="..." format="VST3" size="123" modified="1700000000000" failure="..." slow="1"/>
//!   <FILE path="..." format="VST3" size="123" modified="1700000000000" probed="0" long="1"
//!         loadMs="24310">
//!     <PLUGIN .../>
//!   </FILE>
//!   <FILE path="..." format="VST3" size="123" modified="1700000000000" probed="1" sandbox="1">
//!     <PLUGIN .../>
//!   </FILE>
//! </HYPERION_SCAN_CACHE>
//! ```

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::PluginFormatKind;
use crate::legacy::known_plugins::atomic_replace_text;
use crate::legacy::{self, CatalogueEntry, XmlStyle, XmlTag};

const ROOT: &str = "HYPERION_SCAN_CACHE";
const FILE: &str = "FILE";
const VERSION: &str = "1";

/// Size and modification time of the file a candidate's code lives in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    /// Size in bytes.
    pub size: u64,
    /// Modification time, milliseconds since the Unix epoch.
    pub modified_ms: i64,
}

impl FileStamp {
    /// The stamp of `candidate`; `None` when the file cannot be read (it is then scanned).
    pub fn of(candidate: &Path, format: PluginFormatKind) -> Option<Self> {
        let binary = if format == PluginFormatKind::Vst3 && candidate.is_dir() {
            crate::vst3::module::resolve_binary(candidate).ok()?
        } else {
            candidate.to_path_buf()
        };
        let meta = std::fs::metadata(&binary).ok()?;
        if !meta.is_file() {
            return None;
        }
        let modified = meta.modified().ok()?;
        Some(Self {
            size: meta.len(),
            modified_ms: legacy::millis_since_epoch(modified),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    path: String,
    format: PluginFormatKind,
    stamp: FileStamp,
    /// The types came from a metadata-only probe (no instance was made).
    probed: bool,
    types: Vec<CatalogueEntry>,
    /// Why the last scan of the file gave no type (`types` is then empty).
    failure: Option<String>,
    /// The failure was a timeout of the last, long attempt.
    slow: bool,
    /// The types came from a sandboxed rescan after the module crashed its scan worker.
    sandbox_only: bool,
    /// The last scan needed the long watchdog (its first attempt timed out, or it started
    /// long).
    long: bool,
    /// The module load (library load and entry point) the scan worker measured, in
    /// milliseconds.
    load_ms: Option<u64>,
}

/// Why a file gave no plug-in type in its last scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownFailure<'a> {
    /// The scan report detail of that scan.
    pub detail: &'a str,
    /// It timed out in its last, long attempt and the file has not changed since.
    pub still_slow: bool,
}

/// The scan cache of one installation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanCache {
    entries: Vec<Entry>,
    dirty: bool,
}

impl ScanCache {
    /// Reads the cache file; a missing, unreadable or foreign file gives an empty cache.
    pub fn load(file: &Path) -> Self {
        std::fs::read(file)
            .ok()
            .and_then(|bytes| XmlTag::parse(&String::from_utf8_lossy(&bytes)).ok())
            .and_then(|xml| Self::from_xml(&xml))
            .unwrap_or_default()
    }

    fn from_xml(xml: &XmlTag) -> Option<Self> {
        if !xml.is_named(ROOT) || xml.attr_or_empty("version") != VERSION {
            return None;
        }
        let entries = xml
            .tags()
            .filter(|e| e.is_named(FILE))
            .filter_map(|e| {
                let types: Vec<_> = e.tags().filter_map(CatalogueEntry::from_xml).collect();
                Some(Entry {
                    path: e.attribute("path").filter(|p| !p.is_empty())?.to_owned(),
                    format: legacy::format_kind(e.attr_or_empty("format"))?,
                    stamp: FileStamp {
                        size: e.attr_or_empty("size").parse().ok()?,
                        modified_ms: e.attr_or_empty("modified").parse().ok()?,
                    },
                    probed: e.attr_flag("probed", false),
                    types,
                    failure: e.attribute("failure").map(str::to_owned),
                    slow: e.attr_flag("slow", false),
                    sandbox_only: e.attr_flag("sandbox", false),
                    long: e.attr_flag("long", false),
                    load_ms: e.attribute("loadMs").and_then(|ms| ms.parse().ok()),
                })
                .filter(|entry| entry.types.is_empty() == entry.failure.is_some())
            })
            .collect();
        Some(Self {
            entries,
            dirty: false,
        })
    }

    fn to_xml(&self) -> XmlTag {
        let mut root = XmlTag::new(ROOT);
        root.put_attr("version", VERSION);
        for entry in &self.entries {
            let mut file = XmlTag::new(FILE);
            file.put_attr("path", entry.path.as_str());
            file.put_attr("format", legacy::format_name(entry.format));
            file.put_attr("size", entry.stamp.size.to_string());
            file.put_attr("modified", entry.stamp.modified_ms.to_string());
            file.put_attr("probed", if entry.probed { "1" } else { "0" });
            if entry.sandbox_only {
                file.put_attr("sandbox", "1");
            }
            if entry.long {
                file.put_attr("long", "1");
            }
            if let Some(ms) = entry.load_ms {
                file.put_attr("loadMs", ms.to_string());
            }
            if let Some(failure) = &entry.failure {
                file.put_attr("failure", failure.as_str());
                file.put_attr("slow", if entry.slow { "1" } else { "0" });
            }
            for description in &entry.types {
                file.push_tag(description.to_xml());
            }
            root.push_tag(file);
        }
        root
    }

    /// Writes the cache to `file` (atomically) when it changed since it was loaded or saved.
    ///
    /// # Errors
    /// The file could not be written.
    pub fn save(&mut self, file: &Path) -> io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        atomic_replace_text(file, &self.to_xml().render(&XmlStyle::default()), false)?;
        self.dirty = false;
        Ok(())
    }

    fn position(&self, candidate: &Path, format: PluginFormatKind) -> Option<usize> {
        let text = candidate.to_string_lossy();
        self.entries
            .iter()
            .position(|e| e.format == format && crate::hosting::same_module_path(&e.path, &text))
    }

    /// The types of `candidate` from an earlier scan, when the file still has `stamp`. An entry
    /// from a metadata-only probe answers only when `accept_probed` (a full scan wants the real
    /// bus counts).
    pub fn lookup(
        &self,
        candidate: &Path,
        format: PluginFormatKind,
        stamp: FileStamp,
        accept_probed: bool,
    ) -> Option<&[CatalogueEntry]> {
        let entry = &self.entries[self.position(candidate, format)?];
        (entry.failure.is_none()
            && entry.stamp == stamp
            && (accept_probed || !entry.probed || entry.sandbox_only))
            .then_some(&*entry.types)
    }

    /// `true` when the remembered types of `candidate` (still at `stamp`) came from a
    /// sandboxed rescan after the module crashed its scan worker.
    pub fn is_sandbox_only(
        &self,
        candidate: &Path,
        format: PluginFormatKind,
        stamp: FileStamp,
    ) -> bool {
        self.position(candidate, format)
            .map(|at| &self.entries[at])
            .is_some_and(|e| e.sandbox_only && e.stamp == stamp && e.failure.is_none())
    }

    /// Remembers the types a sandboxed rescan gave a module that crashed its scan worker; a
    /// later scan answers them as "sandbox only" until the file changes or a full rescan.
    pub fn store_sandbox_only(
        &mut self,
        candidate: &Path,
        format: PluginFormatKind,
        stamp: FileStamp,
        types: &[CatalogueEntry],
    ) {
        if types.is_empty() {
            self.forget(candidate, format);
            return;
        }
        self.put(Entry {
            path: candidate.to_string_lossy().into_owned(),
            format,
            stamp,
            probed: true,
            types: types.to_vec(),
            failure: None,
            slow: false,
            sandbox_only: true,
            long: false,
            load_ms: None,
        });
    }

    /// Why `candidate` gave no type in its last scan, if that is how it ended. `stamp` is the
    /// file's current one (`None`: unreadable), for [`KnownFailure::still_slow`].
    pub fn failure(
        &self,
        candidate: &Path,
        format: PluginFormatKind,
        stamp: Option<FileStamp>,
    ) -> Option<KnownFailure<'_>> {
        let entry = &self.entries[self.position(candidate, format)?];
        Some(KnownFailure {
            detail: entry.failure.as_deref()?,
            still_slow: entry.slow && stamp == Some(entry.stamp),
        })
    }

    /// Remembers why a file gave no type; `slow` for a timeout of the last, long attempt.
    pub fn store_failure(
        &mut self,
        candidate: &Path,
        format: PluginFormatKind,
        stamp: FileStamp,
        detail: &str,
        slow: bool,
    ) {
        let entry = Entry {
            path: candidate.to_string_lossy().into_owned(),
            format,
            stamp,
            probed: false,
            types: Vec::new(),
            failure: Some(detail.to_owned()),
            slow,
            sandbox_only: false,
            long: false,
            load_ms: None,
        };
        self.put(entry);
    }

    fn put(&mut self, mut entry: Entry) {
        let at = self.position(Path::new(&entry.path), entry.format);
        // A new result of the same file keeps the load time measured for it.
        if let Some(at) = at
            && entry.load_ms.is_none()
            && self.entries[at].stamp == entry.stamp
        {
            entry.load_ms = self.entries[at].load_ms;
        }
        match at {
            Some(index) if self.entries[index] == entry => return,
            Some(index) => self.entries[index] = entry,
            None => self.entries.push(entry),
        }
        self.dirty = true;
    }

    /// Remembers a valid result. Empty `types` forget the file instead.
    pub fn store(
        &mut self,
        candidate: &Path,
        format: PluginFormatKind,
        stamp: FileStamp,
        probed: bool,
        types: &[CatalogueEntry],
    ) {
        if types.is_empty() {
            self.forget(candidate, format);
            return;
        }
        let entry = Entry {
            path: candidate.to_string_lossy().into_owned(),
            format,
            stamp,
            probed,
            types: types.to_vec(),
            failure: None,
            slow: false,
            sandbox_only: false,
            long: false,
            load_ms: None,
        };
        self.put(entry);
    }

    /// `true` when the last scan of `candidate` needed the long watchdog or timed out in it,
    /// whatever the file's stamp is now.
    pub fn needs_long(&self, candidate: &Path, format: PluginFormatKind) -> bool {
        self.position(candidate, format)
            .is_some_and(|at| self.entries[at].long || self.entries[at].slow)
    }

    /// Marks the entry of `candidate` (stored just before) as needing the long watchdog.
    pub fn mark_long(&mut self, candidate: &Path, format: PluginFormatKind) {
        if let Some(at) = self.position(candidate, format)
            && !self.entries[at].long
        {
            self.entries[at].long = true;
            self.dirty = true;
        }
    }

    /// Records the module load time the scan measured for `candidate` (stored just before; see
    /// [`super::last_module_load`]).
    pub fn set_load_time(&mut self, candidate: &Path, format: PluginFormatKind, load: Duration) {
        let ms = u64::try_from(load.as_millis()).unwrap_or(u64::MAX);
        if let Some(at) = self.position(candidate, format)
            && self.entries[at].load_ms != Some(ms)
        {
            self.entries[at].load_ms = Some(ms);
            self.dirty = true;
        }
    }

    /// The module load time the last scan of `candidate` measured, if it was recorded.
    pub fn load_time(&self, candidate: &Path, format: PluginFormatKind) -> Option<Duration> {
        let at = self.position(candidate, format)?;
        self.entries[at].load_ms.map(Duration::from_millis)
    }

    /// The files whose recorded module load took `threshold` or longer, with their format.
    pub fn slow_loaders(
        &self,
        threshold: Duration,
    ) -> impl Iterator<Item = (&str, PluginFormatKind)> + '_ {
        self.entries
            .iter()
            .filter(move |e| {
                e.load_ms
                    .is_some_and(|ms| Duration::from_millis(ms) >= threshold)
            })
            .map(|e| (e.path.as_str(), e.format))
    }

    /// Drops the entry of `candidate` (it failed this time).
    pub fn forget(&mut self, candidate: &Path, format: PluginFormatKind) {
        if let Some(index) = self.position(candidate, format) {
            self.entries.remove(index);
            self.dirty = true;
        }
    }

    /// Number of files with a remembered result.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// `true` when nothing is remembered.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// The cache file beside the plug-in database `database` (`plugin_scan_cache.xml`).
pub fn cache_file_beside(database: &Path) -> PathBuf {
    database.with_file_name("plugin_scan_cache.xml")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn description(name: &str, file: &str) -> CatalogueEntry {
        CatalogueEntry {
            name: name.to_owned(),
            display_name: name.to_owned(),
            format: "VST3".to_owned(),
            category: "Fx".to_owned(),
            vendor: "Maker".to_owned(),
            version: "1.0".to_owned(),
            location: file.to_owned(),
            class_uid: 7,
            instrument: false,
            file_time_ms: 1,
            scanned_ms: 2,
            inputs: 2,
            outputs: 2,
            shell: false,
            ara: false,
            older_uid: 9,
        }
    }

    const STAMP: FileStamp = FileStamp {
        size: 100,
        modified_ms: 5000,
    };

    #[test]
    fn an_unchanged_file_answers_and_a_changed_one_does_not() {
        let mut cache = ScanCache::default();
        let path = Path::new(r"C:\Plugins\One.vst3");
        let types = [description("One", r"C:\Plugins\One.vst3")];
        cache.store(path, PluginFormatKind::Vst3, STAMP, false, &types);
        let hit = cache.lookup(
            Path::new(r"c:\plugins\ONE.vst3"),
            PluginFormatKind::Vst3,
            STAMP,
            false,
        );
        assert_eq!(hit, Some(&types[..]), "path case is ignored");
        let bigger = FileStamp { size: 101, ..STAMP };
        let newer = FileStamp {
            modified_ms: 5001,
            ..STAMP
        };
        for changed in [bigger, newer] {
            assert!(
                cache
                    .lookup(path, PluginFormatKind::Vst3, changed, false)
                    .is_none()
            );
        }
        assert!(
            cache
                .lookup(path, PluginFormatKind::Clap, STAMP, false)
                .is_none(),
            "another format is another entry"
        );
    }

    #[test]
    fn failures_keep_their_reason_and_slow_files_stay_slow_until_they_change() {
        let mut cache = ScanCache::default();
        let path = Path::new("slow.vst3");
        cache.store_failure(path, PluginFormatKind::Vst3, STAMP, "180 s watchdog", true);
        assert!(
            cache
                .lookup(path, PluginFormatKind::Vst3, STAMP, true)
                .is_none(),
            "a failure is no valid result"
        );
        let known = cache
            .failure(path, PluginFormatKind::Vst3, Some(STAMP))
            .unwrap();
        assert_eq!((known.detail, known.still_slow), ("180 s watchdog", true));
        let changed = FileStamp { size: 1, ..STAMP };
        let known = cache
            .failure(path, PluginFormatKind::Vst3, Some(changed))
            .unwrap();
        assert!(!known.still_slow, "a changed file is scanned again");

        // A crash keeps its reason but is never a reason to skip the file.
        cache.store_failure(path, PluginFormatKind::Vst3, STAMP, "worker exited", false);
        let known = cache
            .failure(path, PluginFormatKind::Vst3, Some(STAMP))
            .unwrap();
        assert_eq!((known.detail, known.still_slow), ("worker exited", false));

        // Round trip through the file format; a later valid scan replaces the failure.
        let again = ScanCache::from_xml(&cache.to_xml()).unwrap();
        assert_eq!(again.entries, cache.entries);
        cache.store(
            path,
            PluginFormatKind::Vst3,
            STAMP,
            false,
            &[description("Slow", "slow.vst3")],
        );
        assert!(
            cache
                .failure(path, PluginFormatKind::Vst3, Some(STAMP))
                .is_none()
        );
    }

    #[test]
    fn sandbox_only_entries_answer_a_full_scan_and_survive_a_reload() {
        let mut cache = ScanCache::default();
        let path = Path::new("crashy.vst3");
        cache.store_sandbox_only(
            path,
            PluginFormatKind::Vst3,
            STAMP,
            &[description("Crashy", "crashy.vst3")],
        );
        assert!(
            cache
                .lookup(path, PluginFormatKind::Vst3, STAMP, false)
                .is_some()
        );
        assert!(cache.is_sandbox_only(path, PluginFormatKind::Vst3, STAMP));
        let other = FileStamp {
            size: STAMP.size + 1,
            ..STAMP
        };
        assert!(!cache.is_sandbox_only(path, PluginFormatKind::Vst3, other));
        let again = ScanCache::from_xml(&cache.to_xml()).unwrap();
        assert!(again.is_sandbox_only(path, PluginFormatKind::Vst3, STAMP));
        // An ordinary valid scan replaces the mark.
        cache.store(
            path,
            PluginFormatKind::Vst3,
            STAMP,
            false,
            &[description("Crashy", "crashy.vst3")],
        );
        assert!(!cache.is_sandbox_only(path, PluginFormatKind::Vst3, STAMP));
    }

    #[test]
    fn probed_entries_answer_only_a_probe() {
        let mut cache = ScanCache::default();
        let path = Path::new("a.vst3");
        cache.store(
            path,
            PluginFormatKind::Vst3,
            STAMP,
            true,
            &[description("A", "a.vst3")],
        );
        assert!(
            cache
                .lookup(path, PluginFormatKind::Vst3, STAMP, false)
                .is_none()
        );
        assert!(
            cache
                .lookup(path, PluginFormatKind::Vst3, STAMP, true)
                .is_some()
        );
    }

    #[test]
    fn a_file_that_needed_the_long_watchdog_is_remembered_across_changes_and_reloads() {
        let path = Path::new("slowly.vst3");
        let mut cache = ScanCache::default();
        assert!(!cache.needs_long(path, PluginFormatKind::Vst3));
        cache.store(
            path,
            PluginFormatKind::Vst3,
            STAMP,
            false,
            &[description("Slowly", "slowly.vst3")],
        );
        assert!(!cache.needs_long(path, PluginFormatKind::Vst3));
        cache.mark_long(path, PluginFormatKind::Vst3);
        assert!(cache.needs_long(Path::new("SLOWLY.vst3"), PluginFormatKind::Vst3));
        let reloaded = ScanCache::from_xml(&cache.to_xml()).unwrap();
        assert!(reloaded.needs_long(path, PluginFormatKind::Vst3));
        // A last attempt that timed out counts too.
        let mut failed = ScanCache::default();
        failed.store_failure(path, PluginFormatKind::Vst3, STAMP, "300 s watchdog", true);
        assert!(failed.needs_long(path, PluginFormatKind::Vst3));
    }

    #[test]
    fn the_module_load_time_is_kept_across_new_results_and_reloads() {
        let (slow, fast) = (Path::new("slow.vst3"), Path::new("fast.vst3"));
        let mut cache = ScanCache::default();
        for (path, name) in [(slow, "Slow"), (fast, "Fast")] {
            cache.store(
                path,
                PluginFormatKind::Vst3,
                STAMP,
                false,
                &[description(name, &path.to_string_lossy())],
            );
        }
        assert_eq!(cache.load_time(slow, PluginFormatKind::Vst3), None);
        cache.set_load_time(slow, PluginFormatKind::Vst3, Duration::from_millis(24_310));
        cache.set_load_time(fast, PluginFormatKind::Vst3, Duration::from_millis(120));
        let threshold = Duration::from_secs(10);
        let slow_ones: Vec<_> = cache.slow_loaders(threshold).collect();
        assert_eq!(slow_ones, [("slow.vst3", PluginFormatKind::Vst3)]);
        // A new result of the unchanged file keeps it; a reload too.
        cache.store(
            slow,
            PluginFormatKind::Vst3,
            STAMP,
            true,
            &[description("Slow", "slow.vst3")],
        );
        let reloaded = ScanCache::from_xml(&cache.to_xml()).unwrap();
        assert_eq!(
            reloaded.load_time(Path::new("SLOW.vst3"), PluginFormatKind::Vst3),
            Some(Duration::from_millis(24_310))
        );
    }

    #[test]
    fn save_and_load_round_trip_and_unchanged_caches_are_not_rewritten() {
        let dir = std::env::temp_dir().join(format!("hyperion-scan-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("plugin_scan_cache.xml");
        let _ = std::fs::remove_file(&file);

        let mut cache = ScanCache::default();
        cache.save(&file).unwrap();
        assert!(!file.exists(), "nothing to write");
        let types = [
            description("One", "one.vst3"),
            description("Two", "one.vst3"),
        ];
        cache.store(
            Path::new("one.vst3"),
            PluginFormatKind::Vst3,
            STAMP,
            false,
            &types,
        );
        cache.save(&file).unwrap();
        let mut loaded = ScanCache::load(&file);
        assert_eq!(loaded.len(), 1);
        assert_eq!(
            loaded.lookup(Path::new("one.vst3"), PluginFormatKind::Vst3, STAMP, false),
            Some(&types[..])
        );

        // Storing the same result again changes nothing; a failure forgets the file.
        loaded.store(
            Path::new("one.vst3"),
            PluginFormatKind::Vst3,
            STAMP,
            false,
            &types,
        );
        assert!(!loaded.dirty);
        loaded.forget(Path::new("ONE.vst3"), PluginFormatKind::Vst3);
        assert!(loaded.is_empty() && loaded.dirty);

        std::fs::write(&file, "not xml").unwrap();
        assert!(ScanCache::load(&file).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_stamp_of_a_bundle_is_its_library() {
        let dir = std::env::temp_dir().join(format!("hyperion-scan-stamp-{}", std::process::id()));
        let bundle = dir.join("Thing.vst3");
        let arch = bundle
            .join("Contents")
            .join(if cfg!(target_os = "windows") {
                "x86_64-win"
            } else if cfg!(target_os = "macos") {
                "MacOS"
            } else {
                "x86_64-linux"
            });
        std::fs::create_dir_all(&arch).unwrap();
        let library = std::fs::read_dir(&arch).unwrap().count();
        assert_eq!(library, 0);
        assert!(FileStamp::of(&bundle, PluginFormatKind::Vst3).is_none());
        let single = dir.join("Single.vst3");
        std::fs::write(&single, b"12345").unwrap();
        assert_eq!(
            FileStamp::of(&single, PluginFormatKind::Vst3).map(|s| s.size),
            Some(5)
        );
        assert!(FileStamp::of(&dir.join("missing.clap"), PluginFormatKind::Clap).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
