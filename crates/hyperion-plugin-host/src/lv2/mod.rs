//! LV2 hosting skeleton (Linux). What exists today is platform independent and tested:
//!
//! * the legacy identifier rules: an LV2 plugin is identified by its URI, not by a file
//!   ([`is_lv2_identifier`]), and its legacy `uniqueId`/`uid` is the URI's string hash
//!   folded below `i32::MAX` ([`uri_class_uid`]);
//! * the standard bundle locations ([`default_search_paths`], `LV2_PATH` first) and the bundle
//!   test ([`is_bundle`]);
//! * the plugin model the world backend fills ([`Lv2PluginInfo`], [`Lv2Port`]) and its mapping to
//!   a [`PluginDescriptor`] (bus layout from the audio ports, category from the plugin class).
//!
//! On Linux with the `lv2-lilv` feature the [`Lv2World`] seam has a backend over the system's
//! `lilv` (ISC; the legacy host used its own copy of lilv/serd/sord) that loads bundles and
//! fills [`Lv2PluginInfo`]. [`Lv2Format::scan`] uses it, the scan candidates are plugin URIs
//! ([`Lv2Format::plugin_uris`]) and the scan worker answers one with its legacy entry
//! ([`Lv2Format::catalogue_entries`], [`catalogue_entry`]). Tested on Linux against the
//! Turtle-only fixture bundle `tests/fixtures/lv2/hyperion_test.lv2`.
//!
//! Platform independent parts of the instance adapter are here and tested everywhere: the
//! `urid:map/unmap` features over one process-wide table ([`urid`]), the `options` feature
//! ([`options`]), port connection plans and control values ([`ports`]), the audio half over a
//! descriptor seam ([`processor`], ports, MIDI in/out, controls, worker responses), the
//! main-thread half ([`controller`], parameters and state through a seam), the
//! real-time safe `worker:schedule` queues ([`worker`]) and the atom sequence buffers of event
//! ports ([`atom`]).
//!
//! Still to come, on Linux only: the instance adapter (the `lilv` instance behind
//! [`processor::RawPlugin`], the worker thread, `state:loadDefaultState`/`threadSafeRestore`);
//! the UI adapter (X11 `ui:parent`, `ui:resize`, `idleInterface`); and the legacy state blob
//! (UTF-8 Turtle from `lilv_state_to_string` with URI `<plugin URI>/savedState`).
//! Off Linux (or without `lv2-lilv`) [`Lv2Format::instantiate`] returns
//! [`PluginError::Unsupported`].

use std::path::{Path, PathBuf};

use hyperion_core::{BusInfo, BusLayout, ChannelLayout};

pub mod atom;
pub mod controller;
#[cfg(all(target_os = "linux", feature = "lv2-lilv"))]
pub mod lilv;
#[cfg(all(target_os = "linux", feature = "lv2-lilv"))]
pub mod lilv_instance;
pub mod options;
pub mod ports;
pub mod processor;
pub mod urid;
pub mod worker;
#[cfg(all(target_os = "linux", feature = "lv2-lilv"))]
pub mod x11_ui;

use crate::legacy::CatalogueEntry;
use crate::{
    InstantiateConfig, PluginCategory, PluginDescriptor, PluginError, PluginFormat,
    PluginFormatKind, PluginInstance,
};

/// `LV2_Feature`: one host feature handed to a plug-in (URI and feature data).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Feature {
    /// Feature URI, NUL-terminated.
    pub uri: *const core::ffi::c_char,
    /// Feature data; its type depends on the URI.
    pub data: *mut core::ffi::c_void,
}

/// LV2 core namespace (`lv2:`).
pub const LV2_CORE: &str = "http://lv2plug.in/ns/lv2core#";

/// Legacy rule for LV2 identifiers: a URI (contains `:`), not an absolute path, no whitespace.
pub fn is_lv2_identifier(identifier: &str) -> bool {
    identifier.contains(':')
        && !Path::new(identifier).is_absolute()
        && !looks_like_windows_absolute(identifier)
        && !identifier.contains([' ', '\t', '\r', '\n'])
}

/// `C:\...` or `C:/...`: absolute on Windows even when checked on another platform.
fn looks_like_windows_absolute(identifier: &str) -> bool {
    let bytes = identifier.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

/// Legacy `uniqueId` (and `uid`) of an LV2 plugin: the URI's string hash taken as
/// unsigned and reduced modulo `i32::MAX`. Kept because 1.x catalogues and project slots store
/// LV2 entries under this id; pinned by test `unique_id_is_the_hash_below_int_max`.
pub fn uri_class_uid(uri: &str) -> i32 {
    let hash = u32::from_ne_bytes(hyperion_compat::hash32_1x(uri).to_ne_bytes());
    // The remainder is below `i32::MAX`, so the conversion cannot fail.
    i32::try_from(hash % i32::MAX.unsigned_abs()).unwrap_or_default()
}

/// Splits an `LV2_PATH`-style list (`:` on Unix, `;` on Windows).
fn split_path_list(list: &str) -> Vec<PathBuf> {
    let separator = if cfg!(windows) { ';' } else { ':' };
    list.split(separator)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// Standard LV2 bundle locations of this platform; `LV2_PATH` replaces them when set.
pub fn default_search_paths() -> Vec<PathBuf> {
    if let Some(list) = std::env::var_os("LV2_PATH") {
        return split_path_list(&list.to_string_lossy());
    }
    platform_search_paths()
}

/// The platform's LV2 bundle locations, whatever `LV2_PATH` says.
fn platform_search_paths() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut paths = Vec::new();
    if cfg!(target_os = "macos") {
        if let Some(home) = &home {
            paths.push(home.join("Library/Audio/Plug-Ins/LV2"));
            paths.push(home.join(".lv2"));
        }
        paths.extend(
            [
                "/usr/local/lib/lv2",
                "/usr/lib/lv2",
                "/Library/Audio/Plug-Ins/LV2",
            ]
            .map(PathBuf::from),
        );
    } else if cfg!(windows) {
        for var in ["APPDATA", "COMMONPROGRAMFILES"] {
            if let Some(dir) = std::env::var_os(var) {
                paths.push(PathBuf::from(dir).join("LV2"));
            }
        }
    } else {
        if let Some(home) = &home {
            paths.push(home.join(".lv2"));
        }
        paths.extend(["/usr/local/lib/lv2", "/usr/lib/lv2"].map(PathBuf::from));
    }
    paths
}

/// An LV2 bundle: a `*.lv2` directory with a `manifest.ttl`.
pub fn is_bundle(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("lv2"))
        && path.join("manifest.ttl").is_file()
}

/// Kind of an LV2 port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lv2PortKind {
    /// `lv2:AudioPort`.
    Audio,
    /// `lv2:ControlPort` (one `f32`).
    Control,
    /// `lv2:CVPort`.
    Cv,
    /// `atom:AtomPort` (MIDI and other events when it supports `midi:MidiEvent`).
    Atom,
}

/// One port of a plugin, as the world backend reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct Lv2Port {
    /// Port index (the `connect_port` index).
    pub index: u32,
    /// `lv2:symbol`.
    pub symbol: String,
    /// `lv2:name`.
    pub name: String,
    /// Port kind.
    pub kind: Lv2PortKind,
    /// `lv2:InputPort` (otherwise output).
    pub input: bool,
    /// `lv2:isSideChain`.
    pub side_chain: bool,
    /// Atom port that carries MIDI.
    pub midi: bool,
    /// Control range and default (`lv2:minimum`, `lv2:maximum`, `lv2:default`).
    pub range: Option<(f32, f32, f32)>,
}

/// What the world backend reads about one plugin.
#[derive(Debug, Clone, PartialEq)]
pub struct Lv2PluginInfo {
    /// Plugin URI (the identifier).
    pub uri: String,
    /// `doap:name`.
    pub name: String,
    /// `doap:maintainer` / project name.
    pub vendor: String,
    /// Class URI (`lv2:InstrumentPlugin`, ...).
    pub class_uri: String,
    /// Human-readable class label.
    pub class_label: String,
    /// URIs of the classes above `class_uri`, nearest first (`lv2:InstrumentPlugin` has
    /// `lv2:GeneratorPlugin`, then `lv2:Plugin`).
    pub class_parents: Vec<String>,
    /// Bundle directory.
    pub bundle: PathBuf,
    /// Shared library (`lv2:binary`).
    pub binary: PathBuf,
    /// Has an X11 UI the host can embed.
    pub has_ui: bool,
    /// Ports in index order.
    pub ports: Vec<Lv2Port>,
}

/// The world seam: loads bundles and lists plugins. The Linux backend wraps `lilv`; tests use a
/// fixed list.
pub trait Lv2World {
    /// Loads every bundle under `paths`.
    fn load(&mut self, paths: &[PathBuf]) -> Result<(), PluginError>;
    /// Every plugin found so far.
    fn plugins(&self) -> Vec<Lv2PluginInfo>;
}

/// Category from the class URI. Generators and instruments are instruments; analysers are
/// analysers; MIDI plugins are note effects.
fn category(info: &Lv2PluginInfo) -> PluginCategory {
    let class = info.class_uri.strip_prefix(LV2_CORE).unwrap_or_default();
    let audio = |input: bool| {
        info.ports
            .iter()
            .any(|p| p.kind == Lv2PortKind::Audio && p.input == input)
    };
    match class {
        "InstrumentPlugin" | "GeneratorPlugin" | "OscillatorPlugin" => PluginCategory::Instrument,
        "AnalyserPlugin" | "SpectralPlugin" => PluginCategory::Analyzer,
        "MIDIPlugin" => PluginCategory::NoteEffect,
        _ if audio(true) || audio(false) => PluginCategory::Effect,
        _ => PluginCategory::Other,
    }
}

/// Channel layout of `count` ports.
fn channels(count: usize) -> ChannelLayout {
    ChannelLayout::from_channel_count(u16::try_from(count).unwrap_or(u16::MAX))
}

/// Bus layout from the audio ports: the main bus holds the ordinary audio ports of each
/// direction, one auxiliary bus the side-chain ports.
pub fn bus_layout(ports: &[Lv2Port]) -> BusLayout {
    let buses = |input: bool| {
        let count = |side_chain: bool| {
            ports
                .iter()
                .filter(|p| {
                    p.kind == Lv2PortKind::Audio && p.input == input && p.side_chain == side_chain
                })
                .count()
        };
        let mut buses = Vec::new();
        if count(false) > 0 {
            buses.push(BusInfo::main(
                if input { "Input" } else { "Output" },
                channels(count(false)),
            ));
        }
        if count(true) > 0 {
            buses.push(BusInfo::aux("Sidechain", channels(count(true))));
        }
        buses
    };
    BusLayout {
        inputs: buses(true),
        outputs: buses(false),
    }
}

/// The scan-cache descriptor of one plugin.
pub fn descriptor(info: &Lv2PluginInfo) -> PluginDescriptor {
    PluginDescriptor {
        format: PluginFormatKind::Lv2,
        id: info.uri.clone(),
        name: info.name.clone(),
        vendor: info.vendor.clone(),
        version: String::new(),
        category: category(info),
        sub_categories: if info.class_label.is_empty() {
            Vec::new()
        } else {
            vec![info.class_label.clone()]
        },
        path: info.bundle.clone(),
        layout: bus_layout(&info.ports),
        has_editor: info.has_ui,
        sdk_version: String::new(),
    }
}

/// `lv2:GeneratorPlugin`.
const GENERATOR: &str = "http://lv2plug.in/ns/lv2core#GeneratorPlugin";

/// The legacy plugin list entry of one plugin, as the scan worker reports an LV2 candidate:
/// identifier = the URI, `uniqueId` = `uid` = [`uri_class_uid`], category = the
/// class label, instrument = `lv2:GeneratorPlugin` or a class below it, channel counts = every
/// audio port of a direction (side chains included), file time = the bundle's, no version.
/// These rules are what 1.x wrote to `plugin_database.xml` for LV2 plug-ins, so its LV2 entries
/// keep resolving; pinned by test `legacy_entries_carry_the_uri_hash_label_and_every_audio_port`.
pub fn catalogue_entry(info: &Lv2PluginInfo) -> CatalogueEntry {
    let audio = |input: bool| {
        let count = info
            .ports
            .iter()
            .filter(|p| p.kind == Lv2PortKind::Audio && p.input == input)
            .count();
        i32::try_from(count).unwrap_or(i32::MAX)
    };
    let id = uri_class_uid(&info.uri);
    CatalogueEntry {
        name: info.name.clone(),
        display_name: info.name.clone(),
        format: crate::legacy::format_name(PluginFormatKind::Lv2).to_owned(),
        category: info.class_label.clone(),
        vendor: info.vendor.clone(),
        version: String::new(),
        location: info.uri.clone(),
        class_uid: id,
        instrument: info.class_uri == GENERATOR
            || info.class_parents.iter().any(|c| c == GENERATOR),
        file_time_ms: crate::legacy::modified_ms(&info.bundle),
        scanned_ms: crate::legacy::millis_since_epoch(std::time::SystemTime::now()),
        inputs: audio(true),
        outputs: audio(false),
        shell: false,
        ara: false,
        older_uid: id,
    }
}

/// LV2 format: discovery, the scan and instances (Linux, `lv2-lilv`).
#[derive(Debug, Default, Clone, Copy)]
pub struct Lv2Format;

impl Lv2Format {
    /// The LV2 format.
    pub fn new() -> Self {
        Self
    }

    /// The scan worker's answer for an LV2 candidate: the legacy entries of the plugin whose URI
    /// is `identifier`, among the bundles in the standard locations ([`default_search_paths`],
    /// `LV2_PATH` first), as the legacy worker resolved a URI. Empty when no bundle there
    /// declares it. Reads Turtle only; no plugin code is loaded.
    ///
    /// # Errors
    /// [`PluginError::Unsupported`] without the `lilv` backend (Linux with `lv2-lilv`).
    pub fn catalogue_entries(&self, identifier: &str) -> Result<Vec<CatalogueEntry>, PluginError> {
        self.catalogue_entries_in(identifier, &default_search_paths())
    }

    /// [`Lv2Format::catalogue_entries`] among the bundles in (or directly inside) `paths`.
    ///
    /// # Errors
    /// [`PluginError::Unsupported`] without the `lilv` backend (Linux with `lv2-lilv`).
    #[cfg(all(target_os = "linux", feature = "lv2-lilv"))]
    pub fn catalogue_entries_in(
        &self,
        identifier: &str,
        paths: &[PathBuf],
    ) -> Result<Vec<CatalogueEntry>, PluginError> {
        let mut world = lilv::LilvWorld::new()?;
        world.load(paths)?;
        Ok(world
            .plugin(identifier)
            .map(|info| catalogue_entry(&info))
            .into_iter()
            .collect())
    }

    /// [`Lv2Format::catalogue_entries`] among the bundles in (or directly inside) `paths`.
    ///
    /// # Errors
    /// [`PluginError::Unsupported`] without the `lilv` backend (Linux with `lv2-lilv`).
    #[cfg(not(all(target_os = "linux", feature = "lv2-lilv")))]
    pub fn catalogue_entries_in(
        &self,
        _identifier: &str,
        _paths: &[PathBuf],
    ) -> Result<Vec<CatalogueEntry>, PluginError> {
        Err(PluginError::Unsupported)
    }

    /// The scan candidates: the URIs of the plugins in the bundles in (or directly inside)
    /// `paths`, sorted, without repeats. Reads Turtle only. Empty without the `lilv` backend
    /// (Linux with `lv2-lilv`), like the legacy host off Linux.
    pub fn plugin_uris(&self, paths: &[PathBuf]) -> Vec<String> {
        #[cfg(all(target_os = "linux", feature = "lv2-lilv"))]
        {
            let Ok(mut world) = lilv::LilvWorld::new() else {
                return Vec::new();
            };
            if world.load(paths).is_err() {
                return Vec::new();
            }
            let mut uris = world.uris();
            uris.sort();
            uris.dedup();
            uris
        }
        #[cfg(not(all(target_os = "linux", feature = "lv2-lilv")))]
        {
            let _ = paths;
            Vec::new()
        }
    }
}

impl PluginFormat for Lv2Format {
    fn kind(&self) -> PluginFormatKind {
        PluginFormatKind::Lv2
    }

    fn default_search_paths(&self) -> Vec<PathBuf> {
        default_search_paths()
    }

    fn is_plugin_path(&self, path: &Path) -> bool {
        is_bundle(path)
    }

    /// The plugins of the bundle at `path` (or of the bundles directly inside that folder).
    /// Needs the `lilv` world backend: Linux with the `lv2-lilv` feature; otherwise
    /// [`PluginError::Unsupported`].
    #[cfg(all(target_os = "linux", feature = "lv2-lilv"))]
    fn scan(&self, path: &Path) -> Result<Vec<PluginDescriptor>, PluginError> {
        let mut world = lilv::LilvWorld::new()?;
        world.load(&[path.to_path_buf()])?;
        Ok(world.plugins().iter().map(descriptor).collect())
    }

    /// The plugins of the bundle at `path`. Needs the `lilv` world backend: Linux with the
    /// `lv2-lilv` feature; otherwise [`PluginError::Unsupported`].
    #[cfg(not(all(target_os = "linux", feature = "lv2-lilv")))]
    fn scan(&self, _path: &Path) -> Result<Vec<PluginDescriptor>, PluginError> {
        Err(PluginError::Unsupported)
    }

    /// A new instance of the plugin whose URI is `descriptor.id`, read from its bundle
    /// (`descriptor.path`; the standard locations when the bundle does not declare it). Needs
    /// the `lilv` backend: Linux with the `lv2-lilv` feature.
    #[cfg(all(target_os = "linux", feature = "lv2-lilv"))]
    fn instantiate(
        &self,
        descriptor: &PluginDescriptor,
        config: &InstantiateConfig,
    ) -> Result<PluginInstance, PluginError> {
        let world = shared_world(&descriptor.path, &descriptor.id)?;
        let (processor, controller) = lilv_instance::create(
            &world,
            &descriptor.id,
            config.sample_rate,
            config.max_block_frames,
        )?;
        Ok(PluginInstance {
            processor: Box::new(processor),
            controller: Box::new(controller),
        })
    }

    /// Instances need the `lilv` backend: Linux with the `lv2-lilv` feature.
    #[cfg(not(all(target_os = "linux", feature = "lv2-lilv")))]
    fn instantiate(
        &self,
        _descriptor: &PluginDescriptor,
        _config: &InstantiateConfig,
    ) -> Result<PluginInstance, PluginError> {
        Err(PluginError::Unsupported)
    }
}

/// The world that declares `uri`: one per bundle, shared by the live instances of its plugins
/// (each instance keeps its world alive; the table holds weak handles). The bundle at `bundle`
/// first; the standard locations when it does not declare the URI.
#[cfg(all(target_os = "linux", feature = "lv2-lilv"))]
fn shared_world(bundle: &Path, uri: &str) -> Result<std::sync::Arc<lilv::LilvWorld>, PluginError> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock, Weak};

    static WORLDS: OnceLock<Mutex<HashMap<PathBuf, Weak<lilv::LilvWorld>>>> = OnceLock::new();
    let table = WORLDS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut table = table
        .lock()
        .map_err(|_| PluginError::LoadFailed("the LV2 world table is poisoned".to_owned()))?;
    table.retain(|_, world| world.strong_count() > 0);
    if let Some(world) = table.get(bundle).and_then(Weak::upgrade)
        && world.plugin(uri).is_some()
    {
        return Ok(world);
    }
    let mut world = lilv::LilvWorld::new()?;
    world.load(&[bundle.to_path_buf()])?;
    if world.plugin(uri).is_none() {
        world = lilv::LilvWorld::new()?;
        world.load(&default_search_paths())?;
        if world.plugin(uri).is_none() {
            return Err(PluginError::NotFound(uri.to_owned()));
        }
        // A world over every location is not one bundle's: not shared.
        return Ok(Arc::new(world));
    }
    let world = Arc::new(world);
    table.insert(bundle.to_path_buf(), Arc::downgrade(&world));
    Ok(world)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(index: u32, kind: Lv2PortKind, input: bool, side_chain: bool) -> Lv2Port {
        Lv2Port {
            index,
            symbol: format!("p{index}"),
            name: format!("Port {index}"),
            kind,
            input,
            side_chain,
            midi: false,
            range: None,
        }
    }

    fn info(class: &str, ports: Vec<Lv2Port>) -> Lv2PluginInfo {
        Lv2PluginInfo {
            uri: "urn:hyperion:test".to_owned(),
            name: "Test".to_owned(),
            vendor: "HyperION".to_owned(),
            class_uri: format!("{LV2_CORE}{class}"),
            class_label: class.trim_end_matches("Plugin").to_owned(),
            class_parents: if class == "InstrumentPlugin" {
                vec![GENERATOR.to_owned(), format!("{LV2_CORE}Plugin")]
            } else {
                vec![format!("{LV2_CORE}Plugin")]
            },
            bundle: PathBuf::from("test.lv2"),
            binary: PathBuf::from("test.lv2/test.so"),
            has_ui: false,
            ports,
        }
    }

    #[test]
    fn legacy_entries_carry_the_uri_hash_label_and_every_audio_port() {
        let synth = info(
            "InstrumentPlugin",
            vec![
                port(0, Lv2PortKind::Atom, true, false),
                port(1, Lv2PortKind::Audio, false, false),
                port(2, Lv2PortKind::Audio, false, false),
            ],
        );
        let entry = catalogue_entry(&synth);
        assert_eq!(entry.location, "urn:hyperion:test");
        assert_eq!(entry.format, "LV2");
        assert_eq!(entry.name, "Test");
        assert_eq!(entry.display_name, "Test");
        assert_eq!(entry.vendor, "HyperION");
        assert_eq!(entry.category, "Instrument");
        assert!(entry.version.is_empty());
        assert!(entry.instrument, "below lv2:GeneratorPlugin");
        assert_eq!(entry.class_uid, uri_class_uid("urn:hyperion:test"));
        assert_eq!(entry.older_uid, entry.class_uid);
        assert_eq!((entry.inputs, entry.outputs), (0, 2));
        assert!(!entry.shell);

        let effect = info(
            "CompressorPlugin",
            vec![
                port(0, Lv2PortKind::Audio, true, false),
                port(1, Lv2PortKind::Audio, true, true),
                port(2, Lv2PortKind::Audio, false, false),
                port(3, Lv2PortKind::Control, true, false),
            ],
        );
        let entry = catalogue_entry(&effect);
        assert!(!entry.instrument);
        assert_eq!(
            (entry.inputs, entry.outputs),
            (2, 1),
            "side chains count, controls do not"
        );
    }

    #[test]
    fn identifiers_follow_the_legacy_rule() {
        assert!(is_lv2_identifier(
            "http://lsp-plug.in/plugins/lv2/comp_mono"
        ));
        assert!(is_lv2_identifier("urn:hyperion:test"));
        assert!(!is_lv2_identifier("/usr/lib/lv2/a.lv2"));
        assert!(!is_lv2_identifier(
            r"C:\Program Files\Common Files\LV2\a.lv2"
        ));
        assert!(!is_lv2_identifier("C:/plugins/a.lv2"));
        assert!(!is_lv2_identifier("http://example.org/with space"));
        assert!(!is_lv2_identifier("no-scheme"));
    }

    #[test]
    fn unique_id_is_the_hash_below_int_max() {
        // `hash32_1x("a") == 97`: small hashes are kept.
        assert_eq!(uri_class_uid("a"), 97);
        for uri in ["urn:hyperion:test", "http://lv2plug.in/plugins/eg-amp"] {
            let hash = u32::from_ne_bytes(hyperion_compat::hash32_1x(uri).to_ne_bytes());
            let id = uri_class_uid(uri);
            assert!(id >= 0);
            assert_eq!(u32::try_from(id).unwrap(), hash % 0x7fff_ffff, "{uri}");
        }
        // A hash with the top bit set folds below `i32::MAX`.
        let negative = (0..)
            .map(|n| format!("urn:x:{n}"))
            .find(|u| hyperion_compat::hash32_1x(u) < 0)
            .unwrap();
        let hash = u32::from_ne_bytes(hyperion_compat::hash32_1x(&negative).to_ne_bytes());
        assert_eq!(
            u32::try_from(uri_class_uid(&negative)).unwrap(),
            hash - 0x7fff_ffff
        );
    }

    #[test]
    fn path_lists_split_on_the_platform_separator() {
        let list = if cfg!(windows) {
            r"C:\a;;D:\b"
        } else {
            "/a::/b"
        };
        assert_eq!(split_path_list(list).len(), 2);
    }

    #[test]
    fn bundles_need_a_manifest() {
        let dir = std::env::temp_dir().join(format!("hyperion-lv2-{}", std::process::id()));
        let bundle = dir.join("Test.LV2");
        std::fs::create_dir_all(&bundle).unwrap();
        assert!(!is_bundle(&bundle));
        std::fs::write(bundle.join("manifest.ttl"), "").unwrap();
        assert!(is_bundle(&bundle));
        assert!(Lv2Format::new().is_plugin_path(&bundle));
        assert!(!is_bundle(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn layout_and_category_come_from_ports_and_class() {
        let effect = info(
            "CompressorPlugin",
            vec![
                port(0, Lv2PortKind::Audio, true, false),
                port(1, Lv2PortKind::Audio, true, false),
                port(2, Lv2PortKind::Audio, true, true),
                port(3, Lv2PortKind::Audio, false, false),
                port(4, Lv2PortKind::Audio, false, false),
                port(5, Lv2PortKind::Control, true, false),
            ],
        );
        let d = descriptor(&effect);
        assert_eq!(d.format, PluginFormatKind::Lv2);
        assert_eq!(d.id, "urn:hyperion:test");
        assert_eq!(d.category, PluginCategory::Effect);
        assert_eq!(d.sub_categories, ["Compressor"]);
        assert_eq!(d.layout.inputs.len(), 2);
        assert_eq!(d.layout.inputs[0].layout, ChannelLayout::Stereo);
        assert_eq!(d.layout.inputs[1].layout, ChannelLayout::Mono);
        assert_eq!(d.layout.outputs.len(), 1);
        assert_eq!(d.layout.main_channels(), 2);

        let synth = info(
            "InstrumentPlugin",
            vec![
                port(0, Lv2PortKind::Atom, true, false),
                port(1, Lv2PortKind::Audio, false, false),
            ],
        );
        let d = descriptor(&synth);
        assert_eq!(d.category, PluginCategory::Instrument);
        assert!(d.layout.inputs.is_empty());
        assert_eq!(d.layout.outputs[0].layout, ChannelLayout::Mono);

        assert_eq!(
            descriptor(&info("AnalyserPlugin", Vec::new())).category,
            PluginCategory::Analyzer
        );
        assert_eq!(
            descriptor(&info("MIDIPlugin", Vec::new())).category,
            PluginCategory::NoteEffect
        );
        assert_eq!(
            descriptor(&info("Plugin", Vec::new())).category,
            PluginCategory::Other
        );
    }

    #[cfg(not(all(target_os = "linux", feature = "lv2-lilv")))]
    #[test]
    fn without_the_world_backend_the_scan_is_unsupported() {
        let format = Lv2Format::new();
        assert_eq!(format.kind(), PluginFormatKind::Lv2);
        assert!(matches!(
            format.scan(Path::new("x.lv2")),
            Err(PluginError::Unsupported)
        ));
        assert!(matches!(
            format.catalogue_entries("urn:hyperion:test"),
            Err(PluginError::Unsupported)
        ));
        assert!(format.plugin_uris(&[PathBuf::from("x")]).is_empty());
    }
}
