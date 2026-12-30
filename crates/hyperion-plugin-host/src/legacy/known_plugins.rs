//! The plugin catalogue file of the legacy host, `PluginDatabase\plugin_database.xml`
//! Root `KNOWNPLUGINS`, `PLUGIN` children in list order, then
//! one `BLACKLISTED id="<path>"` per blacklisted file, written in the default multi-line layout
//! with the UTF-8 header and replaced atomically with a `.backup` sibling.
//!
//! List semantics follow the legacy host, including its quirks: a new or loaded entry goes to
//! the **front** of the list (so a load followed by a save reverses the order), a duplicate
//! (same file, `uniqueId` and `uid`) replaces the existing entry in place, and the
//! store does not rewrite the file while the list still renders to the text it loaded.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::catalogue_entry::CatalogueEntry;
use super::{XmlStyle, XmlTag};

/// Root tag of the catalogue.
pub const ROOT_TAG: &str = "KNOWNPLUGINS";
/// Tag of a blacklist entry.
pub const BLACKLISTED_TAG: &str = "BLACKLISTED";
/// Tag of a "sandbox only" module (a Hyperion addition after the blacklist; the legacy loader
/// ignores tags it does not know): the module crashed the scan worker and was listed from a
/// sandboxed rescan, so it is only ever loaded in a sandbox.
pub const SANDBOX_ONLY_TAG: &str = "SANDBOXONLY";

/// In-memory catalogue with the legacy list semantics.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginCatalogue {
    entries: Vec<CatalogueEntry>,
    blocked: Vec<String>,
    sandbox_only: Vec<String>,
}

impl PluginCatalogue {
    /// Empty list.
    pub fn new() -> Self {
        Self::default()
    }

    /// Known plugin classes in list order.
    pub fn entries(&self) -> &[CatalogueEntry] {
        &self.entries
    }

    /// Blocked files and identifiers (written as `BLACKLISTED`) in insertion order.
    pub fn blocked(&self) -> &[String] {
        &self.blocked
    }

    /// Adds a description: a duplicate replaces the listed entry in place and returns `false`;
    /// otherwise the entry is inserted at the front and `true` is returned.
    pub fn upsert(&mut self, description: CatalogueEntry) -> bool {
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|d| d.same_entry_as(&description))
        {
            *existing = description;
            return false;
        }
        self.entries.insert(0, description);
        true
    }

    /// Removes every entry that is a duplicate of `description`.
    pub fn remove_entry(&mut self, description: &CatalogueEntry) {
        self.entries.retain(|d| !d.same_entry_as(description));
    }

    /// Entries whose file/identifier is `file`.
    pub fn entries_for_file<'a>(
        &'a self,
        file: &'a str,
    ) -> impl Iterator<Item = &'a CatalogueEntry> + 'a {
        self.entries.iter().filter(move |d| d.location == file)
    }

    /// Removes every entry of `file` (before a re-scan of that file).
    pub fn remove_file(&mut self, file: &str) {
        self.entries.retain(|d| d.location != file);
    }

    /// Blocks `id` unless it already is.
    pub fn block(&mut self, id: impl Into<String>) {
        let id = id.into();
        if !self.blocked.contains(&id) {
            self.blocked.push(id);
        }
    }

    /// Unblocks `id`.
    pub fn unblock(&mut self, id: &str) {
        self.blocked.retain(|b| b != id);
    }

    /// `true` when `id` is blocked.
    pub fn is_blocked(&self, id: &str) -> bool {
        self.blocked.iter().any(|b| b == id)
    }

    /// Modules listed "sandbox only", in insertion order (see [`SANDBOX_ONLY_TAG`]).
    pub fn sandbox_only(&self) -> &[String] {
        &self.sandbox_only
    }

    /// Marks `file` "sandbox only" or clears the mark (a later ordinary valid scan clears it).
    pub fn set_sandbox_only(&mut self, file: impl Into<String>, sandbox_only: bool) {
        let file = file.into();
        let listed = self.is_sandbox_only(&file);
        if sandbox_only && !listed {
            self.sandbox_only.push(file);
        } else if !sandbox_only && listed {
            self.sandbox_only
                .retain(|f| !crate::hosting::same_module_path(f, &file));
        }
    }

    /// `true` when `file` is listed "sandbox only" (compared with
    /// [`crate::hosting::same_module_path`]).
    pub fn is_sandbox_only(&self, file: &str) -> bool {
        self.sandbox_only
            .iter()
            .any(|f| crate::hosting::same_module_path(f, file))
    }

    /// Empties the list, the blacklist and the "sandbox only" marks.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.blocked.clear();
        self.sandbox_only.clear();
    }

    /// The `KNOWNPLUGINS` element.
    pub fn to_xml(&self) -> XmlTag {
        let mut root = XmlTag::new(ROOT_TAG);
        for description in &self.entries {
            root.push_tag(description.to_xml());
        }
        for id in &self.blocked {
            root.push_tag(XmlTag::new(BLACKLISTED_TAG))
                .put_attr("id", id.as_str());
        }
        for file in &self.sandbox_only {
            root.push_tag(XmlTag::new(SANDBOX_ONLY_TAG))
                .put_attr("id", file.as_str());
        }
        root
    }

    /// The file text (default multi-line layout with header).
    pub fn to_text(&self) -> String {
        self.to_xml().render(&XmlStyle::default())
    }

    /// Rebuilds a list from a `KNOWNPLUGINS` element with the legacy load rules: children in
    /// document order, `BLACKLISTED` ids added once, `PLUGIN` entries offered to `accept` and
    /// then added with [`Self::upsert`]; other tags are ignored. Returns `None` for another
    /// root tag; otherwise the list and whether `accept` dropped anything.
    pub fn from_xml(
        xml: &XmlTag,
        mut accept: impl FnMut(&CatalogueEntry) -> bool,
    ) -> Option<(Self, bool)> {
        if !xml.is_named(ROOT_TAG) {
            return None;
        }
        let mut list = Self::new();
        let mut dropped = false;
        for child in xml.tags() {
            if child.is_named(BLACKLISTED_TAG) {
                list.block(child.attr_or_empty("id"));
                continue;
            }
            if child.is_named(SANDBOX_ONLY_TAG) {
                list.set_sandbox_only(child.attr_or_empty("id"), true);
                continue;
            }
            let Some(description) = CatalogueEntry::from_xml(child) else {
                continue;
            };
            if accept(&description) {
                list.upsert(description);
            } else {
                dropped = true;
            }
        }
        Some((list, dropped))
    }
}

/// `<file name>.backup` next to `target`.
pub fn backup_path(target: &Path) -> PathBuf {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(".backup");
    target.with_file_name(name)
}

/// A hidden temporary sibling of `target` for an atomic replace.
fn temporary_sibling(target: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let mut name = std::ffi::OsString::from(".");
    name.push(target.file_name().unwrap_or_default());
    name.push(format!(
        ".{:x}{:x}{:x}.tmp",
        std::process::id(),
        stamp,
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    target.with_file_name(name)
}

fn ensure_parent(target: &Path) -> io::Result<()> {
    match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => fs::create_dir_all(parent),
        _ => Ok(()),
    }
}

/// Copies an existing `target` to its `.backup` sibling atomically (no-op when `target` does
/// not exist).
fn update_backup(target: &Path) -> io::Result<()> {
    if !target.is_file() {
        return Ok(());
    }
    let backup = backup_path(target);
    let temporary = temporary_sibling(&backup);
    let copied = fs::copy(target, &temporary).and_then(|n| {
        if n == fs::metadata(target)?.len() {
            Ok(())
        } else {
            Err(io::Error::other("backup copy is incomplete"))
        }
    });
    if let Err(error) = copied.and_then(|()| fs::rename(&temporary, &backup)) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(())
}

/// Replaces `target` with `text` (UTF-8) without ever leaving a truncated file: the text is
/// written to a hidden sibling, flushed, verified and renamed over the target. With
/// `keep_backup` the previous file is first copied to `<name>.backup`.
pub fn atomic_replace_text(target: &Path, text: &str, keep_backup: bool) -> io::Result<()> {
    atomic_replace_data(target, text.as_bytes(), keep_backup)
}

/// [`atomic_replace_text`] for raw bytes.
pub fn atomic_replace_data(target: &Path, data: &[u8], keep_backup: bool) -> io::Result<()> {
    ensure_parent(target)?;
    if keep_backup {
        update_backup(target)?;
    }
    let temporary = temporary_sibling(target);
    let result = (|| {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        if fs::read(&temporary)? != data {
            return Err(io::Error::other("temporary file verification failed"));
        }
        fs::rename(&temporary, target)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// Reads `path` as a catalogue; `None` when it is missing, unreadable or not `KNOWNPLUGINS`.
fn read_valid(path: &Path) -> Option<XmlTag> {
    let bytes = fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    XmlTag::parse(text).ok().filter(|x| x.is_named(ROOT_TAG))
}

/// Persistence of the catalogue file with the legacy rules: load from the file or its backup,
/// skip writes while nothing changed, keep the backup unless the primary file is damaged.
#[derive(Debug, Clone)]
pub struct PluginDatabaseStore {
    path: PathBuf,
    baseline: Option<String>,
    recovered_backup: bool,
}

impl PluginDatabaseStore {
    /// Store for the catalogue at `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            baseline: None,
            recovered_backup: false,
        }
    }

    /// Catalogue path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `true` when the last load fell back to the `.backup` file.
    pub fn recovered_backup(&self) -> bool {
        self.recovered_backup
    }

    /// Loads the catalogue (primary file, else its backup). Entries `accept` rejects are
    /// dropped and force the next [`Self::save`] to write. Returns `None` when neither file
    /// holds a catalogue.
    pub fn load(&mut self, accept: impl FnMut(&CatalogueEntry) -> bool) -> Option<PluginCatalogue> {
        let mut xml = read_valid(&self.path);
        self.recovered_backup = false;
        if xml.is_none() {
            xml = read_valid(&backup_path(&self.path));
            self.recovered_backup = xml.is_some();
        }
        let Some((list, dropped)) = xml.and_then(|x| PluginCatalogue::from_xml(&x, accept)) else {
            self.baseline = Some(PluginCatalogue::new().to_text());
            return None;
        };
        self.baseline = (!dropped).then(|| list.to_text());
        Some(list)
    }

    /// Writes `list` unless its text equals what was loaded or last saved. Returns whether the
    /// file was written.
    pub fn save(&mut self, list: &PluginCatalogue) -> io::Result<bool> {
        let text = list.to_text();
        let unchanged = self.baseline.as_deref() == Some(text.as_str());
        if unchanged && !self.recovered_backup {
            return Ok(false);
        }
        if unchanged && read_valid(&self.path).is_some() {
            // Another instance repaired the primary file since the fallback load; keep it.
            self.recovered_backup = false;
            return Ok(false);
        }
        // Never replace the last good backup with a damaged primary file.
        let keep_backup = read_valid(&self.path).is_some();
        atomic_replace_text(&self.path, &text, keep_backup)?;
        self.baseline = Some(text);
        self.recovered_backup = false;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, file: &str, uid: i32) -> CatalogueEntry {
        CatalogueEntry {
            name: name.into(),
            display_name: name.into(),
            format: "VST3".into(),
            category: "Fx".into(),
            vendor: "M".into(),
            version: "1".into(),
            location: file.into(),
            class_uid: uid,
            inputs: 2,
            outputs: 2,
            ..CatalogueEntry::default()
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hyperion-plugin-host-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn file_text_layout() {
        let mut list = PluginCatalogue::new();
        list.upsert(entry("A", r"C:\p.vst3", 1));
        list.block(r"C:\bad.vst3");
        let expected = concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n",
            "\r\n",
            "<KNOWNPLUGINS>\r\n",
            "  <PLUGIN name=\"A\" format=\"VST3\" category=\"Fx\" manufacturer=\"M\" version=\"1\"\r\n",
            "          file=\"C:\\p.vst3\" uniqueId=\"1\" isInstrument=\"0\" fileTime=\"0\" infoUpdateTime=\"0\"\r\n",
            "          numInputs=\"2\" numOutputs=\"2\" isShell=\"0\" hasARAExtension=\"0\"\r\n",
            "          uid=\"0\"/>\r\n",
            "  <BLACKLISTED id=\"C:\\bad.vst3\"/>\r\n",
            "</KNOWNPLUGINS>\r\n"
        );
        assert_eq!(list.to_text(), expected);
        assert_eq!(
            PluginCatalogue::new().to_text(),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n\r\n<KNOWNPLUGINS/>\r\n"
        );
    }

    #[test]
    fn sandbox_only_marks_follow_the_blacklist_and_round_trip() {
        let mut list = PluginCatalogue::new();
        list.upsert(entry("A", r"C:\crashy.vst3", 1));
        list.block(r"C:\bad.vst3");
        list.set_sandbox_only(r"C:\crashy.vst3", true);
        list.set_sandbox_only(r"c:\CRASHY.vst3", true);
        assert_eq!(
            list.sandbox_only(),
            [r"C:\crashy.vst3"],
            "once, case ignored"
        );
        let text = list.to_text();
        assert!(text.contains(
            "  <BLACKLISTED id=\"C:\\bad.vst3\"/>\r\n  <SANDBOXONLY id=\"C:\\crashy.vst3\"/>\r\n"
        ));
        let xml = XmlTag::parse(&text).unwrap();
        let (again, _) = PluginCatalogue::from_xml(&xml, |_| true).unwrap();
        assert!(again.is_sandbox_only(r"C:\crashy.vst3"));
        assert_eq!(again.blocked(), [r"C:\bad.vst3"]);
        list.set_sandbox_only(r"C:\CRASHY.VST3", false);
        assert!(list.sandbox_only().is_empty());
        list.set_sandbox_only("x", true);
        list.clear();
        assert!(list.sandbox_only().is_empty());
    }

    #[test]
    fn list_semantics() {
        let mut list = PluginCatalogue::new();
        assert!(list.upsert(entry("A", "a", 1)));
        assert!(list.upsert(entry("B", "b", 2)));
        assert_eq!(list.entries()[0].name, "B", "new entries go to the front");
        let mut renamed = entry("A2", "a", 1);
        renamed.version = "2".into();
        assert!(!list.upsert(renamed), "a duplicate replaces in place");
        assert_eq!(list.entries()[1].name, "A2");
        list.block("x");
        list.block("x");
        assert_eq!(list.blocked(), ["x"]);
        assert!(list.is_blocked("x"));
        list.unblock("x");
        assert!(!list.is_blocked("x"));
        assert_eq!(list.entries_for_file("b").count(), 1);
        list.remove_file("b");
        assert_eq!(list.entries().len(), 1);
        list.remove_entry(&entry("", "a", 1));
        assert!(list.entries().is_empty());
    }

    #[test]
    fn load_reverses_order_like_the_legacy_host() {
        let mut list = PluginCatalogue::new();
        list.upsert(entry("A", "a", 1));
        list.upsert(entry("B", "b", 2));
        list.block("bad");
        let text = list.to_text();
        let xml = XmlTag::parse(&text).unwrap();
        let (loaded, dropped) = PluginCatalogue::from_xml(&xml, |_| true).unwrap();
        assert!(!dropped);
        let names: Vec<_> = loaded.entries().iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["A", "B"]);
        assert_eq!(loaded.blocked(), ["bad"]);

        let (filtered, dropped) = PluginCatalogue::from_xml(&xml, |d| d.name != "A").unwrap();
        assert!(dropped);
        assert_eq!(filtered.entries().len(), 1);
        assert!(PluginCatalogue::from_xml(&XmlTag::new("OTHER"), |_| true).is_none());
    }

    #[test]
    fn store_skips_unchanged_saves_and_keeps_a_backup() {
        let dir = scratch("store");
        let path = dir.join("plugin_database.xml");
        let mut store = PluginDatabaseStore::new(&path);
        assert!(store.load(|_| true).is_none());

        let mut list = PluginCatalogue::new();
        list.upsert(entry("A", "a", 1));
        assert!(store.save(&list).unwrap());
        let first = fs::read(&path).unwrap();
        assert_eq!(first, list.to_text().as_bytes());
        assert!(
            !store.save(&list).unwrap(),
            "unchanged list is not rewritten"
        );

        list.upsert(entry("B", "b", 2));
        assert!(store.save(&list).unwrap());
        assert_eq!(
            fs::read(backup_path(&path)).unwrap(),
            first,
            "previous file kept"
        );

        // A fresh store does not touch the file when the loaded list is saved unchanged.
        let before = fs::read(&path).unwrap();
        let mut again = PluginDatabaseStore::new(&path);
        let loaded = again.load(|_| true).unwrap();
        assert!(!again.recovered_backup());
        assert!(!again.save(&loaded).unwrap());
        assert_eq!(fs::read(&path).unwrap(), before);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn store_recovers_from_the_backup() {
        let dir = scratch("recover");
        let path = dir.join("plugin_database.xml");
        let mut list = PluginCatalogue::new();
        list.upsert(entry("A", "a", 1));
        fs::write(backup_path(&path), list.to_text()).unwrap();
        fs::write(&path, "<KNOWNPLUG").unwrap();

        let mut store = PluginDatabaseStore::new(&path);
        let loaded = store.load(|_| true).unwrap();
        assert!(store.recovered_backup());
        assert_eq!(loaded.entries().len(), 1);
        assert!(store.save(&loaded).unwrap(), "damaged primary is repaired");
        assert_eq!(fs::read_to_string(&path).unwrap(), list.to_text());
        assert_eq!(
            fs::read_to_string(backup_path(&path)).unwrap(),
            list.to_text(),
            "the damaged primary never replaces the good backup"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropped_entries_force_a_rewrite() {
        let dir = scratch("dropped");
        let path = dir.join("plugin_database.xml");
        let mut list = PluginCatalogue::new();
        list.upsert(entry("A", "a", 1));
        list.upsert(entry("B", "b", 2));
        fs::write(&path, list.to_text()).unwrap();
        let mut store = PluginDatabaseStore::new(&path);
        let loaded = store.load(|d| d.name == "A").unwrap();
        assert!(store.save(&loaded).unwrap());
        let _ = fs::remove_dir_all(&dir);
    }
}
