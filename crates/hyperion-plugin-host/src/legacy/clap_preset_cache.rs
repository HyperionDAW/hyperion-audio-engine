//! Remembered CLAP preset lists, `PluginDatabase\ClapPresets\<hash>.xml`.
//!
//! Preset discovery runs plug-in code and may crawl thousands of files, so the legacy host kept
//! the result of one discovery per plug-in on disk and read that small XML file right away the
//! next time:
//!
//! ```xml
//! <CLAP_PRESETS plugin="com.vendor.synth" module="C:\...\Synth.clap" stamp="123456:1700000000000">
//!   <PRESET name="Warm Pad" kind="0" location="C:\...\Warm Pad.preset" loadKey=""/>
//! </CLAP_PRESETS>
//! ```
//!
//! * File name: hex of the 64-bit string hash of `<module path>|<plug-in id>`, plus `.xml`.
//! * `stamp`: `<module file size>:<modification time in ms since 1970>`; a list is only used
//!   while plug-in id, module path and stamp all match, so a plug-in update discovers again.
//!   New preset files of the user do not change the stamp (legacy behaviour): the application
//!   offers a rescan by deleting the entry ([`ClapPresetCache::forget`]).
//! * `kind`: the CLAP location kind (0 file, 1 inside the plug-in); `loadKey` empty when none.
//! * Entries without a name are skipped; at most [`MAX_PRESETS`] are read.
//!
//! The folder always comes from the caller (the application's own profile folder); the
//! installed legacy application's folder is never written.

use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use hyperion_compat::numtext::{hash64_1x, hex64};
use hyperion_compat::xml::{XmlStyle, XmlTag};

use super::known_plugins::atomic_replace_text;

/// Folder name inside the plug-in database folder.
pub const FOLDER_NAME: &str = "ClapPresets";
/// Presets read from one remembered list at most.
pub const MAX_PRESETS: usize = 4096;
/// `kind` of a preset file (`CLAP_PRESET_DISCOVERY_LOCATION_FILE`).
pub const KIND_FILE: u32 = 0;
/// `kind` of a preset inside the plug-in (`CLAP_PRESET_DISCOVERY_LOCATION_PLUGIN`).
pub const KIND_PLUGIN: u32 = 1;

/// One remembered preset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedPreset {
    /// Display name (never empty in a list that was read).
    pub name: String,
    /// CLAP location kind ([`KIND_FILE`], [`KIND_PLUGIN`]).
    pub kind: u32,
    /// File path for [`KIND_FILE`]; empty for [`KIND_PLUGIN`].
    pub location: String,
    /// Entry inside the location; empty when the location holds one preset.
    pub load_key: String,
}

/// The remembered lists in one folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClapPresetCache {
    folder: PathBuf,
}

impl ClapPresetCache {
    /// The cache in `folder` (`<plug-in database>/ClapPresets`); created on the first write.
    pub fn new(folder: impl Into<PathBuf>) -> Self {
        Self {
            folder: folder.into(),
        }
    }

    /// The folder.
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// The file of one plug-in of one module.
    pub fn file_for(&self, module_path: &str, plugin_id: &str) -> PathBuf {
        let key = format!("{module_path}|{plugin_id}");
        self.folder.join(format!("{}.xml", hex64(hash64_1x(&key))))
    }

    /// The remembered list, or `None` when there is none for this plug-in, module path and
    /// module stamp (missing or unreadable file, other plug-in, updated module).
    pub fn read(&self, module_path: &str, plugin_id: &str) -> Option<Vec<CachedPreset>> {
        let text = std::fs::read_to_string(self.file_for(module_path, plugin_id)).ok()?;
        decode(&text, module_path, plugin_id, &module_stamp(module_path))
    }

    /// Remembers `presets` for the module as it is on disk now (atomic write).
    pub fn write(
        &self,
        module_path: &str,
        plugin_id: &str,
        presets: &[CachedPreset],
    ) -> io::Result<()> {
        let text = encode(module_path, plugin_id, &module_stamp(module_path), presets);
        atomic_replace_text(&self.file_for(module_path, plugin_id), &text, false)
    }

    /// Drops the remembered list so the next request discovers again. `Ok(false)` when there
    /// was none.
    pub fn forget(&self, module_path: &str, plugin_id: &str) -> io::Result<bool> {
        match std::fs::remove_file(self.file_for(module_path, plugin_id)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// `<size>:<modification time in ms>` of the module file; `0:0` when it cannot be read.
pub fn module_stamp(module_path: &str) -> String {
    let (size, modified) = std::fs::metadata(module_path)
        .map(|m| {
            let ms = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis());
            (m.len(), ms)
        })
        .unwrap_or((0, 0));
    format!("{size}:{modified}")
}

/// The file text of a list.
pub fn encode(module_path: &str, plugin_id: &str, stamp: &str, presets: &[CachedPreset]) -> String {
    let mut root = XmlTag::new("CLAP_PRESETS");
    root.put_attr("plugin", plugin_id);
    root.put_attr("module", module_path);
    root.put_attr("stamp", stamp);
    for preset in presets {
        let mut item = XmlTag::new("PRESET");
        item.put_attr("name", preset.name.as_str());
        item.put_int_attr("kind", i64::from(preset.kind));
        item.put_attr("location", preset.location.as_str());
        item.put_attr("loadKey", preset.load_key.as_str());
        root.push_tag(item);
    }
    root.render(&XmlStyle::new())
}

/// Reads a list from file text; `None` unless root tag, plug-in id, module path and stamp match.
pub fn decode(
    text: &str,
    module_path: &str,
    plugin_id: &str,
    stamp: &str,
) -> Option<Vec<CachedPreset>> {
    let root = XmlTag::parse(text).ok()?;
    if !root.is_named("CLAP_PRESETS")
        || root.attr_or_empty("plugin") != plugin_id
        || root.attr_or_empty("module") != module_path
        || root.attr_or_empty("stamp") != stamp
    {
        return None;
    }
    Some(
        root.tags()
            .filter(|e| e.is_named("PRESET"))
            .map(|e| CachedPreset {
                name: e.attr_or_empty("name").to_owned(),
                kind: u32::try_from(e.attr_int("kind", 0)).unwrap_or(KIND_FILE),
                location: e.attr_or_empty("location").to_owned(),
                load_key: e.attr_or_empty("loadKey").to_owned(),
            })
            .filter(|p| !p.name.is_empty())
            .take(MAX_PRESETS)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preset(name: &str, kind: u32, location: &str, key: &str) -> CachedPreset {
        CachedPreset {
            name: name.to_owned(),
            kind,
            location: location.to_owned(),
            load_key: key.to_owned(),
        }
    }

    #[test]
    fn text_matches_the_legacy_layout() {
        let list = [
            preset("Warm & Wide", KIND_FILE, "C:\\P\\Warm.preset", ""),
            preset("Init", KIND_PLUGIN, "", "factory/0"),
        ];
        let text = encode("C:\\M\\Synth.clap", "com.v.synth", "10:20", &list);
        assert_eq!(
            text,
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n\r\n\
             <CLAP_PRESETS plugin=\"com.v.synth\" module=\"C:\\M\\Synth.clap\" stamp=\"10:20\">\r\n  \
             <PRESET name=\"Warm &amp; Wide\" kind=\"0\" location=\"C:\\P\\Warm.preset\" loadKey=\"\"/>\r\n  \
             <PRESET name=\"Init\" kind=\"1\" location=\"\" loadKey=\"factory/0\"/>\r\n\
             </CLAP_PRESETS>\r\n"
        );
        assert_eq!(
            decode(&text, "C:\\M\\Synth.clap", "com.v.synth", "10:20").as_deref(),
            Some(&list[..])
        );
    }

    #[test]
    fn a_list_is_used_only_for_the_same_plugin_module_and_stamp() {
        let text = encode("m.clap", "id", "1:2", &[preset("A", KIND_FILE, "a", "")]);
        assert!(decode(&text, "m.clap", "id", "1:2").is_some());
        assert_eq!(decode(&text, "m.clap", "other", "1:2"), None);
        assert_eq!(decode(&text, "n.clap", "id", "1:2"), None);
        assert_eq!(decode(&text, "m.clap", "id", "1:3"), None, "updated module");
        assert_eq!(decode("<OTHER/>", "m.clap", "id", "1:2"), None);
        assert_eq!(decode("not xml", "m.clap", "id", "1:2"), None);
    }

    #[test]
    fn nameless_entries_are_skipped_and_the_list_is_capped() {
        let mut list = vec![preset("", KIND_FILE, "x", "")];
        list.extend((0..MAX_PRESETS + 5).map(|i| preset(&format!("P{i}"), KIND_FILE, "x", "")));
        let text = encode("m", "id", "s", &list);
        let read = decode(&text, "m", "id", "s").unwrap();
        assert_eq!(read.len(), MAX_PRESETS);
        assert_eq!(read[0].name, "P0");
        // An empty remembered list is still a list (the plug-in has no presets).
        assert_eq!(
            decode(&encode("m", "id", "s", &[]), "m", "id", "s"),
            Some(Vec::new())
        );
    }

    #[test]
    fn lists_round_trip_on_disk_until_the_module_changes() {
        let dir =
            std::env::temp_dir().join(format!("hyp-clap-preset-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let module = dir.join("Synth.clap");
        std::fs::write(&module, b"one").unwrap();
        let module_text = module.to_string_lossy().into_owned();
        let cache = ClapPresetCache::new(dir.join(FOLDER_NAME));

        assert_eq!(cache.read(&module_text, "id"), None);
        let list = vec![preset("A", KIND_FILE, "a.preset", "k")];
        cache.write(&module_text, "id", &list).unwrap();
        let file = cache.file_for(&module_text, "id");
        assert!(file.is_file());
        let expected = format!("{}.xml", hex64(hash64_1x(&format!("{module_text}|id"))));
        assert_eq!(file.file_name().unwrap().to_string_lossy(), expected);
        assert_eq!(cache.read(&module_text, "id"), Some(list.clone()));
        assert_eq!(cache.read(&module_text, "other"), None);

        // A module of another size has another stamp.
        std::fs::write(&module, b"longer").unwrap();
        assert_eq!(cache.read(&module_text, "id"), None);
        cache.write(&module_text, "id", &list).unwrap();
        assert!(cache.forget(&module_text, "id").unwrap());
        assert!(!cache.forget(&module_text, "id").unwrap());
        assert_eq!(cache.read(&module_text, "id"), None);
        assert_eq!(module_stamp("no/such/module.clap"), "0:0");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
