//! Byte goldens of the files this crate writes from catalogue entries: the 1.x
//! `plugin_database.xml` (`KNOWNPLUGINS`), the scan cache beside it and the preset library's
//! per-plug-in files (program list, recent list, folder and key names). They were recorded on
//! the code before the 2026-12-18 rename of the entry type and its fields; the attribute names
//! are the 1.x file format and must not change with the Rust names. Re-record only for a
//! deliberate format change: `HYPERION_BLESS_CATALOGUE=1` rewrites the files under
//! `tests/fixtures/catalogue_golden`.

use std::path::{Path, PathBuf};

use hyperion_plugin_host::PluginFormatKind;
use hyperion_plugin_host::legacy::preset_library::{self, PresetLibrary};
use hyperion_plugin_host::legacy::{CatalogueEntry, PluginCatalogue, PluginDatabaseStore};
use hyperion_plugin_host::scan::{FileStamp, ScanCache};

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/catalogue_golden")
}

fn check(name: &str, bytes: &[u8]) {
    let file = golden_dir().join(name);
    if std::env::var_os("HYPERION_BLESS_CATALOGUE").is_some() {
        std::fs::create_dir_all(golden_dir()).unwrap();
        std::fs::write(&file, bytes).unwrap();
        return;
    }
    let want = std::fs::read(&file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
    assert!(
        want == bytes,
        "{name} differs from its golden:\n--- golden\n{}\n--- now\n{}",
        String::from_utf8_lossy(&want),
        String::from_utf8_lossy(bytes)
    );
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "hyperion-catalogue-golden-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn effect() -> CatalogueEntry {
    CatalogueEntry {
        name: "Pro-C 3".into(),
        display_name: "Pro-C 3".into(),
        format: "VST3".into(),
        category: "Fx|Dynamics".into(),
        vendor: "FabFilter".into(),
        version: "3.0.0.0".into(),
        location: r"C:\Program Files\Common Files\VST3\FabFilter\FabFilter Pro-C 3.vst3".into(),
        class_uid: 0xb37b_25e6_u32.cast_signed(),
        instrument: false,
        file_time_ms: 0x19b_b503_6040,
        scanned_ms: 0x19f_97e6_7b88,
        inputs: 4,
        outputs: 2,
        shell: false,
        ara: false,
        older_uid: 0x1712_f256,
    }
}

fn instrument() -> CatalogueEntry {
    CatalogueEntry {
        name: "Clavinet Stereo".into(),
        display_name: "Clavinet Stereo (Waves)".into(),
        format: "CLAP".into(),
        category: "Instrument|Waves".into(),
        vendor: "Waves".into(),
        version: "16.7.33.189".into(),
        location: "com.waves.clavinet".into(),
        class_uid: 0x5554_7257,
        instrument: true,
        file_time_ms: 0x19c_2e36_23b2,
        scanned_ms: 0x19f_97dd_8b28,
        inputs: 0,
        outputs: 2,
        shell: true,
        ara: true,
        older_uid: 0x7536_11b7,
    }
}

#[test]
fn known_plugins_file_bytes_are_unchanged() {
    let mut list = PluginCatalogue::new();
    list.upsert(effect());
    list.upsert(instrument());
    list.block(r"C:\VST3\Broken.vst3");
    list.set_sandbox_only(r"C:\VST3\Shaky.vst3", true);
    check("known_plugins.xml", list.to_text().as_bytes());

    let dir = scratch("db");
    let file = dir.join("plugin_database.xml");
    let mut store = PluginDatabaseStore::new(&file);
    assert!(store.save(&list).unwrap());
    let saved = std::fs::read(&file).unwrap();
    check("plugin_database.xml", &saved);
    let back = PluginDatabaseStore::new(&file).load(|_| true).unwrap();
    let sorted = |entries: &[CatalogueEntry]| {
        let mut v = entries.to_vec();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    };
    assert_eq!(sorted(back.entries()), sorted(list.entries()));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn scan_cache_file_bytes_are_unchanged() {
    let dir = scratch("cache");
    let stamp = FileStamp {
        size: 123_456,
        modified_ms: 0x19b_b503_6040,
    };
    let mut cache = ScanCache::default();
    cache.store(
        Path::new(&effect().location),
        PluginFormatKind::Vst3,
        stamp,
        true,
        &[effect()],
    );
    cache.store_sandbox_only(
        Path::new(r"C:\CLAP\Waves.clap"),
        PluginFormatKind::Clap,
        stamp,
        &[instrument()],
    );
    cache.store_failure(
        Path::new(r"C:\VST3\Broken.vst3"),
        PluginFormatKind::Vst3,
        stamp,
        "timed out",
        true,
    );
    cache.mark_long(Path::new(r"C:\VST3\Broken.vst3"), PluginFormatKind::Vst3);
    cache.set_load_time(
        Path::new(&effect().location),
        PluginFormatKind::Vst3,
        std::time::Duration::from_millis(250),
    );
    let file = dir.join("plugin_database.scan-cache.xml");
    cache.save(&file).unwrap();
    let saved = std::fs::read(&file).unwrap();
    check("scan_cache.xml", &saved);
    assert_eq!(ScanCache::load(&file).len(), cache.len());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn preset_library_bytes_and_names_are_unchanged() {
    let dir = scratch("presets");
    let library = PresetLibrary::new(&dir);
    let mut names = String::new();
    for plugin in [effect(), instrument()] {
        let rel = |p: PathBuf| {
            p.strip_prefix(&dir)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        };
        names.push_str(&format!(
            "key {}\nfolder {}\ndefault {}\nprograms {}\n",
            preset_library::plugin_key(&plugin),
            rel(library.folder_for(&plugin)),
            rel(library.default_file(&plugin)),
            rel(library.programs_file(&plugin)),
        ));
        let programs = vec![
            "Init".to_owned(),
            " Bright Lead ".to_owned(),
            "Pad".to_owned(),
        ];
        assert!(library.remember_programs(&plugin, &programs).unwrap());
        let bytes = std::fs::read(library.programs_file(&plugin)).unwrap();
        check(
            &format!("programs-{}.json", plugin.format.to_lowercase()),
            &bytes,
        );
        let preset = library.folder_for(&plugin).join("Warm.hyperpreset");
        library.note_recent(&plugin, &preset).unwrap();
    }
    names.push_str(&format!("recent {}\n", {
        let p = library.recent_file();
        p.strip_prefix(&dir)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/")
    }));
    check("preset_names.txt", names.as_bytes());
    // The recent list stores absolute paths (JSON-escaped); the scratch folder and the path
    // separator are the machine's, the rest is pinned.
    let recent = std::fs::read_to_string(library.recent_file()).unwrap_or_default();
    let root = dir.to_string_lossy().replace('\\', "\\\\");
    check(
        "recent.txt",
        recent
            .replace(&root, "<root>")
            .replace("\\\\", "/")
            .as_bytes(),
    );
    let _ = std::fs::remove_dir_all(dir);
}
