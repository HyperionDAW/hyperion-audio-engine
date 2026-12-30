//! The plug-in preset library folder: where presets,
//! defaults, cached program names and recently loaded presets live, and how files are named.
//!
//! ```text
//! <root>/<legal plug-in name>/*.hyperionpluginpreset | *.vst3preset
//! <root>/_Defaults/<key>.hyperionpluginpreset    (Set as Default)
//! <root>/_Programs/<key>.json                    (cached program names)
//! <root>/_Recent.json                            (recently loaded, per plug-in key)
//! ```
//!
//! `root` is always passed in: it is this application's own "Plugin Presets" folder. The
//! installed legacy application's folders are never written; pointing a
//! [`PresetLibrary`] at one is only for read-only import.
//!
//! Every function takes the plug-in's canonical description: for stock effects and instruments
//! the caller maps a slot's own description to its registry entry first.
//! Loading into a slot, saving a slot, undo records and track names belong to the application.
//! Main thread (file I/O).

use std::cmp::Ordering;
use std::io;
use std::path::{Path, PathBuf};

use hyperion_compat::json::{self, JsonLayout};
use hyperion_compat::numtext::hash64_1x;
use hyperion_compat::{Datum, Object};

use super::known_plugins::atomic_replace_text;
use super::{CatalogueEntry, hex64};

/// Extension of HyperION presets.
pub const PRESET_EXTENSION: &str = "hyperionpluginpreset";
/// Extension of VST3 presets.
pub const VST3_EXTENSION: &str = "vst3preset";
/// Folder of "Set as Default" presets.
pub const DEFAULTS_FOLDER: &str = "_Defaults";
/// Folder of cached program names.
pub const PROGRAMS_FOLDER: &str = "_Programs";
/// Recently loaded presets.
pub const RECENT_FILE: &str = "_Recent.json";
/// Paths kept per plug-in in the recent list.
pub const MAX_RECENT: usize = 12;
/// Recent presets offered by default.
pub const DEFAULT_RECENT: usize = 8;
/// Program names cached at most.
pub const MAX_PROGRAMS: usize = 1024;
/// Characters of the plug-in name in a key.
const KEY_NAME_CHARS: usize = 40;
/// Largest file read as a preset document.
const MAX_PRESET_BYTES: u64 = 64 * 1024 * 1024;
/// `format` value of a HyperION preset document.
const PRESET_FORMAT: &str = "HyperIONPluginPreset";

/// 1.x preset file naming: the shared 1.x file-name rule
/// ([`hyperion_compat::text::legal_file_name_1x`]).
pub fn legal_file_name(text: &str) -> String {
    hyperion_compat::text::legal_file_name_1x(text)
}

/// The plug-in's folder name: its trimmed legal name, `"Plugin"` when empty.
pub fn folder_name(plugin: &CatalogueEntry) -> String {
    let name = plugin.name.trim();
    legal_file_name(if name.is_empty() { "Plugin" } else { name })
}

/// The key of defaults, program lists and recents: stable when the plug-in moves (format,
/// name and ids, not the path): `<legal name, 40 characters>-<hex(64-bit 1.x string hash of
/// "format:name:uniqueId:uid"))>`.
pub fn plugin_key(plugin: &CatalogueEntry) -> String {
    let identity = format!(
        "{}:{}:{}:{}",
        plugin.format, plugin.name, plugin.class_uid, plugin.older_uid
    );
    let name: String = legal_file_name(plugin.name.trim())
        .chars()
        .take(KEY_NAME_CHARS)
        .collect();
    format!("{name}-{}", hex64(hash64_1x(&identity)))
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(extension))
}

/// A HyperION or VST3 preset file (by extension).
pub fn is_preset_file(path: &Path) -> bool {
    has_extension(path, PRESET_EXTENSION) || has_extension(path, VST3_EXTENSION)
}

/// A VST3 preset file (by extension).
pub fn is_vst3_preset(path: &Path) -> bool {
    has_extension(path, VST3_EXTENSION)
}

/// The name shown for a preset file: its stem without a Quick Save suffix (`-` and 12 or more
/// digits).
pub fn preset_name(path: &Path) -> String {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    match stem.rfind('-') {
        Some(dash)
            if stem.len() - dash > 12 && stem[dash + 1..].chars().all(|c| c.is_ascii_digit()) =>
        {
            stem[..dash].to_owned()
        }
        _ => stem,
    }
}

/// The plug-in identifier stored in a HyperION preset (`None` for VST3 presets, large files
/// and other documents).
pub fn preset_plugin_id(path: &Path) -> Option<String> {
    if is_vst3_preset(path) || std::fs::metadata(path).ok()?.len() > MAX_PRESET_BYTES {
        return None;
    }
    let document = json::parse(&std::fs::read_to_string(path).ok()?).ok()?;
    (document.member("format").to_text_1x() == PRESET_FORMAT)
        .then(|| document.member("plugin").to_text_1x())
}

/// Natural order for preset names: case-insensitive, digit runs by value ("Pad 2" < "Pad 10").
pub fn natural_order(a: &str, b: &str) -> Ordering {
    let mut a = a.chars().peekable();
    let mut b = b.chars().peekable();
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let take = |it: &mut core::iter::Peekable<core::str::Chars<'_>>| {
                    let mut digits = String::new();
                    while let Some(c) = it.next_if(char::is_ascii_digit) {
                        digits.push(c);
                    }
                    digits
                };
                let (da, db) = (take(&mut a), take(&mut b));
                let (ta, tb) = (da.trim_start_matches('0'), db.trim_start_matches('0'));
                let order = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if order != Ordering::Equal {
                    return order;
                }
            }
            (Some(x), Some(y)) => {
                let (lx, ly) = (x.to_lowercase().next(), y.to_lowercase().next());
                if lx != ly {
                    // Punctuation and spaces sort before letters and digits.
                    return match (x.is_alphanumeric(), y.is_alphanumeric()) {
                        (false, true) => Ordering::Less,
                        (true, false) => Ordering::Greater,
                        _ => lx.cmp(&ly),
                    };
                }
                a.next();
                b.next();
            }
        }
    }
}

/// Splits a counter off a file stem: `Warm(4)` gives `("Warm", 4)`, anything else the whole
/// stem and 1. The counter is digits in the last brackets, which close the stem (trailing spaces
/// allowed) and do not open it; empty or too-large digits count as 0.
fn stem_counter(stem: &str) -> (&str, u64) {
    let counted = stem
        .trim_end()
        .strip_suffix(')')
        .and_then(|before| before.rfind('(').map(|open| (open, &before[open + 1..])))
        .filter(|(open, digits)| *open > 0 && digits.bytes().all(|b| b.is_ascii_digit()));
    match counted {
        Some((open, digits)) => (&stem[..open], digits.parse().unwrap_or(0)),
        None => (stem, 1),
    }
}

/// 1.x preset file naming for a taken name: `path` itself while it is free, else the first free
/// `<stem>(<n>).<ext>` beside it, counting on from the stem's own counter ([`stem_counter`]).
pub fn nonexistent_sibling(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let extension = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let (base, counter) = stem_counter(&stem);
    (counter.saturating_add(1)..)
        .map(|n| path.with_file_name(format!("{base}({n}){extension}")))
        .find(|candidate| !candidate.exists())
        .unwrap_or_else(|| path.to_path_buf())
}

/// One preset library root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetLibrary {
    root: PathBuf,
}

impl PresetLibrary {
    /// A library in `root` (this application's "Plugin Presets" folder).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The root folder.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The plug-in's preset folder.
    pub fn folder_for(&self, plugin: &CatalogueEntry) -> PathBuf {
        self.root.join(folder_name(plugin))
    }

    /// Its "Set as Default" preset.
    pub fn default_file(&self, plugin: &CatalogueEntry) -> PathBuf {
        self.root
            .join(DEFAULTS_FOLDER)
            .join(format!("{}.{PRESET_EXTENSION}", plugin_key(plugin)))
    }

    /// Its cached program names.
    pub fn programs_file(&self, plugin: &CatalogueEntry) -> PathBuf {
        self.root
            .join(PROGRAMS_FOLDER)
            .join(format!("{}.json", plugin_key(plugin)))
    }

    /// The recent list.
    pub fn recent_file(&self) -> PathBuf {
        self.root.join(RECENT_FILE)
    }

    /// The plug-in's presets in natural name order. Older builds also saved presets under the
    /// plug-in window's own name (`window_name`, which differs only for some stock effects) and
    /// as `<root>/<folder name>.hyperionpluginpreset`; both are listed too.
    pub fn list(&self, plugin: &CatalogueEntry, window_name: Option<&str>) -> Vec<PathBuf> {
        let mut files = preset_files_in(&self.folder_for(plugin));
        let folder = folder_name(plugin);
        if let Some(window) = window_name.map(|w| legal_file_name(w.trim()))
            && !window.is_empty()
            && window != folder
        {
            files.extend(preset_files_in(&self.root.join(window)));
        }
        let older = self.root.join(format!("{folder}.{PRESET_EXTENSION}"));
        if older.is_file() {
            files.push(older);
        }
        files.sort_by(|a, b| natural_order(&preset_name(a), &preset_name(b)));
        files
    }

    /// A new file for a preset called `name` (the plug-in name when blank), numbered instead of
    /// overwriting. Creates the plug-in's folder.
    ///
    /// # Errors
    /// The folder could not be created.
    pub fn file_for_name(&self, plugin: &CatalogueEntry, name: &str) -> io::Result<PathBuf> {
        let folder = self.folder_for(plugin);
        std::fs::create_dir_all(&folder)?;
        let name = name.trim();
        let legal = legal_file_name(if name.is_empty() { &plugin.name } else { name });
        Ok(nonexistent_sibling(
            &folder.join(format!("{legal}.{PRESET_EXTENSION}")),
        ))
    }

    fn read_recent_document(&self) -> Object {
        std::fs::read_to_string(self.recent_file())
            .ok()
            .and_then(|text| json::parse(&text).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
    }

    /// The plug-in's recently loaded presets that still exist, newest first, at most `maximum`.
    pub fn recent(&self, plugin: &CatalogueEntry, maximum: usize) -> Vec<PathBuf> {
        let mut paths = recent_paths(&self.read_recent_document(), &plugin_key(plugin));
        paths.truncate(maximum);
        paths
    }

    /// Puts `file` first in the plug-in's recent list (12 kept).
    ///
    /// # Errors
    /// The list could not be written.
    pub fn note_recent(&self, plugin: &CatalogueEntry, file: &Path) -> io::Result<()> {
        let key = plugin_key(plugin);
        let mut document = self.read_recent_document();
        let mut paths = recent_paths(&document, &key);
        paths.retain(|p| p != file);
        paths.insert(0, file.to_path_buf());
        paths.truncate(MAX_RECENT);
        let list: Vec<Datum> = paths
            .iter()
            .map(|p| Datum::from(p.to_string_lossy().into_owned()))
            .collect();
        document.set(key, list);
        std::fs::create_dir_all(&self.root)?;
        atomic_replace_text(
            &self.recent_file(),
            &json::to_string(&Datum::from(document), &JsonLayout::default()),
            false,
        )
    }

    /// The next (`forward`) or previous preset after the most recently loaded one, wrapping;
    /// the first or last when none of the list was loaded yet. `None` without presets.
    pub fn neighbour(
        &self,
        plugin: &CatalogueEntry,
        window_name: Option<&str>,
        forward: bool,
    ) -> Option<PathBuf> {
        let files = self.list(plugin, window_name);
        let count = files.len();
        if count == 0 {
            return None;
        }
        let latest = self.recent(plugin, 1).into_iter().next();
        let current = latest.and_then(|r| files.iter().position(|f| *f == r));
        let index = match current {
            None if forward => 0,
            None => count - 1,
            Some(i) if forward => (i + 1) % count,
            Some(i) => (i + count - 1) % count,
        };
        files.into_iter().nth(index)
    }

    /// Caches the plug-in's program names (trimmed, at most 1024) so lists can show them
    /// without an instance. Only plug-ins with more than one program are cached; an unchanged
    /// list is not rewritten. Returns whether the file was written.
    ///
    /// # Errors
    /// The file could not be written.
    pub fn remember_programs(&self, plugin: &CatalogueEntry, names: &[String]) -> io::Result<bool> {
        let names = &names[..names.len().min(MAX_PROGRAMS)];
        if names.len() <= 1 {
            return Ok(false);
        }
        let list: Vec<Datum> = names.iter().map(|n| Datum::from(n.trim())).collect();
        let text = json::to_string(&Datum::from(list), &JsonLayout::default());
        let file = self.programs_file(plugin);
        if std::fs::read_to_string(&file).is_ok_and(|current| current == text) {
            return Ok(false);
        }
        atomic_replace_text(&file, &text, false)?;
        Ok(true)
    }

    /// The cached program names (empty when none are cached).
    pub fn cached_programs(&self, plugin: &CatalogueEntry) -> Vec<String> {
        std::fs::read_to_string(self.programs_file(plugin))
            .ok()
            .and_then(|text| json::parse(&text).ok())
            .and_then(|v| {
                v.as_array()
                    .map(|items| items.iter().map(Datum::to_text_1x).collect())
            })
            .unwrap_or_default()
    }

    /// Whether a default preset is set.
    pub fn has_default(&self, plugin: &CatalogueEntry) -> bool {
        self.default_file(plugin).is_file()
    }

    /// Removes the default preset.
    ///
    /// # Errors
    /// The file exists but could not be removed.
    pub fn clear_default(&self, plugin: &CatalogueEntry) -> io::Result<()> {
        match std::fs::remove_file(self.default_file(plugin)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

fn preset_files_in(folder: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(folder)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.is_file() && is_preset_file(p))
                .collect()
        })
        .unwrap_or_default()
}

fn recent_paths(document: &Object, key: &str) -> Vec<PathBuf> {
    document
        .member(key)
        .as_array()
        .unwrap_or_default()
        .iter()
        .map(|v| PathBuf::from(v.to_text_1x()))
        .filter(|p| p.is_absolute() && p.is_file())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synth() -> CatalogueEntry {
        CatalogueEntry {
            name: "Super: Synth".to_owned(),
            format: "VST3".to_owned(),
            class_uid: -5,
            older_uid: 77,
            location: "C:\\Plugins\\Super.vst3".to_owned(),
            ..CatalogueEntry::default()
        }
    }

    fn scratch(name: &str) -> PresetLibrary {
        let dir = std::env::temp_dir()
            .join("hyperion-preset-library")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        PresetLibrary::new(dir)
    }

    #[test]
    fn names_and_keys_follow_the_legacy_rules() {
        assert_eq!(legal_file_name("a/b:c?d"), "abcd");
        let short = legal_file_name(&format!("{}.wav", "x".repeat(200)));
        assert_eq!(short.chars().count(), 128);
        assert!(short.ends_with("x.wav"), "a short extension is kept");
        let long = legal_file_name(&format!("{}.hyperionpluginpreset", "x".repeat(200)));
        assert_eq!(
            long,
            "x".repeat(128),
            "a long extension is cut like the rest"
        );
        assert_eq!(legal_file_name(&"y".repeat(200)).chars().count(), 128);

        let plugin = synth();
        assert_eq!(folder_name(&plugin), "Super Synth");
        let blank = CatalogueEntry::default();
        assert_eq!(folder_name(&blank), "Plugin");
        let key = plugin_key(&plugin);
        let expected = hex64(hash64_1x("VST3:Super: Synth:-5:77"));
        assert_eq!(key, format!("Super Synth-{expected}"));
        assert!(
            plugin_key(&blank).starts_with('-'),
            "no fallback name in keys"
        );
        let mut moved = plugin.clone();
        moved.location = "D:\\Elsewhere\\Super.vst3".to_owned();
        assert_eq!(plugin_key(&moved), key, "path independent");
        let mut renamed = CatalogueEntry {
            name: "N".repeat(60),
            ..plugin
        };
        assert_eq!(plugin_key(&renamed).split('-').next().unwrap().len(), 40);
        renamed.name = "Other".into();
        assert_ne!(plugin_key(&renamed), key);
    }

    #[test]
    fn taken_names_count_on_like_1x() {
        assert_eq!(stem_counter("Warm(4)"), ("Warm", 4));
        assert_eq!(stem_counter("Warm (12)  "), ("Warm ", 12));
        assert_eq!(stem_counter("Warm()"), ("Warm", 0));
        assert_eq!(stem_counter("Warm(99999999999999999999)"), ("Warm", 0));
        assert_eq!(
            stem_counter("(3)"),
            ("(3)", 1),
            "brackets may not open the stem"
        );
        assert_eq!(stem_counter("Warm(x)"), ("Warm(x)", 1));
        assert_eq!(stem_counter("Warm(2)b"), ("Warm(2)b", 1));
        assert_eq!(stem_counter("Warm"), ("Warm", 1));

        let library = scratch("siblings");
        let dir = library.root().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        let taken = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, "").unwrap();
            path
        };
        let free = dir.join("Free.txt");
        assert_eq!(nonexistent_sibling(&free), free);
        assert_eq!(nonexistent_sibling(&taken("Warm()")), dir.join("Warm(1)"));
        assert_eq!(
            nonexistent_sibling(&taken("(3).txt")),
            dir.join("(3)(2).txt")
        );
        assert_eq!(
            nonexistent_sibling(&taken("A(7) .txt")),
            dir.join("A(8).txt")
        );
        taken("B(2).txt");
        assert_eq!(nonexistent_sibling(&taken("B.txt")), dir.join("B(3).txt"));

        let mut long = "z".repeat(130);
        long.push_str(".abcdefghij");
        let cut = legal_file_name(&long);
        assert_eq!(
            cut,
            format!("{}.abcdefghij", "z".repeat(117)),
            "10-letter extension kept"
        );
        long.push('k');
        assert_eq!(
            legal_file_name(&long),
            "z".repeat(128),
            "11 letters: cut from the end"
        );
    }

    #[test]
    fn preset_names_hide_quick_save_suffixes() {
        assert_eq!(
            preset_name(Path::new("a/Bright-1731600000123.hyperionpluginpreset")),
            "Bright"
        );
        assert_eq!(
            preset_name(Path::new("Bright-2024.hyperionpluginpreset")),
            "Bright-2024"
        );
        assert_eq!(preset_name(Path::new("Pad.vst3preset")), "Pad");
        assert!(is_preset_file(Path::new("x.HyperionPluginPreset")));
        assert!(!is_preset_file(Path::new("x.json")));
    }

    #[test]
    fn natural_order_sorts_numbers_by_value() {
        let mut names = vec!["Pad 10", "pad 2", "Pad 1", "Bass", "_Init"];
        names.sort_by(|a, b| natural_order(a, b));
        assert_eq!(names, ["_Init", "Bass", "Pad 1", "pad 2", "Pad 10"]);
        assert_eq!(natural_order("a", "A"), Ordering::Equal);
        assert_eq!(natural_order("Pad", "Pad 2"), Ordering::Less);
    }

    #[test]
    fn listing_numbering_and_layout() {
        let library = scratch("list");
        let plugin = synth();
        assert!(library.list(&plugin, None).is_empty());
        let first = library.file_for_name(&plugin, "  Warm ").unwrap();
        assert_eq!(
            first,
            library
                .root()
                .join("Super Synth")
                .join("Warm.hyperionpluginpreset")
        );
        std::fs::write(&first, "{}").unwrap();
        let second = library.file_for_name(&plugin, "Warm").unwrap();
        assert_eq!(second.file_name().unwrap(), "Warm(2).hyperionpluginpreset");
        std::fs::write(&second, "{}").unwrap();
        let third = library.file_for_name(&plugin, "Warm(2)").unwrap();
        assert_eq!(third.file_name().unwrap(), "Warm(3).hyperionpluginpreset");
        let unnamed = library.file_for_name(&plugin, " ").unwrap();
        assert_eq!(
            unnamed.file_name().unwrap(),
            "Super Synth.hyperionpluginpreset"
        );

        std::fs::write(
            library.folder_for(&plugin).join("Bright.vst3preset"),
            "VST3",
        )
        .unwrap();
        std::fs::write(library.folder_for(&plugin).join("notes.txt"), "").unwrap();
        let window = library.root().join("Super Window");
        std::fs::create_dir_all(&window).unwrap();
        std::fs::write(window.join("Old Window.hyperionpluginpreset"), "{}").unwrap();
        std::fs::write(
            library.root().join("Super Synth.hyperionpluginpreset"),
            "{}",
        )
        .unwrap();
        let names: Vec<String> = library
            .list(&plugin, Some("Super Window"))
            .iter()
            .map(|p| preset_name(p))
            .collect();
        assert_eq!(
            names,
            ["Bright", "Old Window", "Super Synth", "Warm", "Warm(2)"]
        );
        assert_eq!(library.list(&plugin, None).len(), 4);

        assert_eq!(
            library.default_file(&plugin),
            library
                .root()
                .join("_Defaults")
                .join(format!("{}.hyperionpluginpreset", plugin_key(&plugin)))
        );
        assert!(!library.has_default(&plugin));
        library.clear_default(&plugin).unwrap();
        assert_eq!(library.recent_file(), library.root().join("_Recent.json"));
    }

    #[test]
    fn recents_and_neighbours() {
        let library = scratch("recent");
        let plugin = synth();
        let folder = library.folder_for(&plugin);
        std::fs::create_dir_all(&folder).unwrap();
        let files: Vec<PathBuf> = ["A", "B", "C"]
            .iter()
            .map(|n| {
                let p = folder.join(format!("{n}.hyperionpluginpreset"));
                std::fs::write(&p, "{}").unwrap();
                p
            })
            .collect();
        assert_eq!(
            library.neighbour(&plugin, None, true),
            Some(files[0].clone())
        );
        assert_eq!(
            library.neighbour(&plugin, None, false),
            Some(files[2].clone())
        );
        library.note_recent(&plugin, &files[2]).unwrap();
        assert_eq!(
            library.neighbour(&plugin, None, true),
            Some(files[0].clone()),
            "wraps"
        );
        assert_eq!(
            library.neighbour(&plugin, None, false),
            Some(files[1].clone())
        );
        library.note_recent(&plugin, &files[0]).unwrap();
        library.note_recent(&plugin, &files[2]).unwrap();
        assert_eq!(
            library.recent(&plugin, DEFAULT_RECENT),
            [files[2].clone(), files[0].clone()]
        );
        std::fs::remove_file(&files[0]).unwrap();
        assert_eq!(
            library.recent(&plugin, DEFAULT_RECENT),
            [files[2].clone()],
            "missing files drop out"
        );
        for i in 0..20 {
            let p = folder.join(format!("R{i}.hyperionpluginpreset"));
            std::fs::write(&p, "{}").unwrap();
            library.note_recent(&plugin, &p).unwrap();
        }
        assert_eq!(library.recent(&plugin, 100).len(), MAX_RECENT);
        let text = std::fs::read_to_string(library.recent_file()).unwrap();
        assert!(text.contains(&plugin_key(&plugin)));
    }

    #[test]
    fn program_names_are_cached_once() {
        let library = scratch("programs");
        let plugin = synth();
        assert!(
            !library
                .remember_programs(&plugin, &["Only".into()])
                .unwrap(),
            "one program"
        );
        let names = vec![" Init ".to_owned(), "Bright".to_owned()];
        assert!(library.remember_programs(&plugin, &names).unwrap());
        assert!(
            !library.remember_programs(&plugin, &names).unwrap(),
            "unchanged"
        );
        assert_eq!(library.cached_programs(&plugin), ["Init", "Bright"]);
        let many: Vec<String> = (0..2000).map(|i| format!("P{i}")).collect();
        library.remember_programs(&plugin, &many).unwrap();
        assert_eq!(library.cached_programs(&plugin).len(), MAX_PROGRAMS);
        assert!(
            library
                .cached_programs(&CatalogueEntry::default())
                .is_empty()
        );
    }

    #[test]
    fn preset_identity_is_read_from_hyperion_documents() {
        let library = scratch("identity");
        let root = library.root();
        let preset = root.join("a.hyperionpluginpreset");
        std::fs::write(
            &preset,
            r#"{"format": "HyperIONPluginPreset", "plugin": "VST3-X-1-2"}"#,
        )
        .unwrap();
        assert_eq!(preset_plugin_id(&preset).as_deref(), Some("VST3-X-1-2"));
        let other = root.join("b.hyperionpluginpreset");
        std::fs::write(&other, r#"{"format": "Other"}"#).unwrap();
        assert_eq!(preset_plugin_id(&other), None);
        let vst3 = root.join("c.vst3preset");
        std::fs::write(&vst3, "VST3").unwrap();
        assert_eq!(preset_plugin_id(&vst3), None);
    }
}
