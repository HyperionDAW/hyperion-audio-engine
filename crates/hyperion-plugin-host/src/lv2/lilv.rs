//! The [`Lv2World`] backend over the system's `lilv` library (ISC), Linux, behind the
//! `lv2-lilv` feature (the feature makes the build link `liblilv-0`).
//!
//! It reads what [`Lv2PluginInfo`] needs for the scan cache, and is tested on Linux against the
//! Turtle-only fixture bundle `tests/fixtures/lv2/hyperion_test.lv2` (`tests/it/lv2_scan.rs`).
//! Instances come from [`LilvWorld::instantiate_raw`] ([`super::lilv_instance`]); UIs and
//! state are not written yet.

use core::ffi::{CStr, c_char, c_void};
use core::mem::ManuallyDrop;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::{Mutex, MutexGuard, PoisonError};

use super::{
    LV2_CORE, Lv2PluginInfo, Lv2Port, Lv2PortKind, Lv2World, default_search_paths, is_bundle,
    platform_search_paths,
};
use crate::PluginError;

const ATOM_PORT: &str = "http://lv2plug.in/ns/ext/atom#AtomPort";
const MIDI_EVENT: &str = "http://lv2plug.in/ns/ext/midi#MidiEvent";
const X11_UI: &str = "http://lv2plug.in/ns/extensions/ui#X11UI";

/// Opaque `lilv` objects.
#[repr(C)]
struct Opaque {
    _private: [u8; 0],
}
type World = Opaque;
type Node = Opaque;
type Plugins = Opaque;
type Plugin = Opaque;
type PluginClass = Opaque;
type PluginClasses = Opaque;
type Port = Opaque;
type Uis = Opaque;
type Ui = Opaque;
type Iter = c_void;

#[link(name = "lilv-0")]
unsafe extern "C" {
    fn lilv_world_new() -> *mut World;
    fn lilv_world_free(world: *mut World);
    fn lilv_world_load_bundle(world: *mut World, bundle_uri: *const Node);
    fn lilv_world_load_specifications(world: *mut World);
    fn lilv_world_load_plugin_classes(world: *mut World);
    fn lilv_world_get_all_plugins(world: *const World) -> *const Plugins;
    fn lilv_new_uri(world: *mut World, uri: *const c_char) -> *mut Node;
    fn lilv_new_file_uri(world: *mut World, host: *const c_char, path: *const c_char) -> *mut Node;
    fn lilv_node_free(node: *mut Node);
    fn lilv_node_as_string(node: *const Node) -> *const c_char;
    fn lilv_node_as_float(node: *const Node) -> f32;
    fn lilv_node_is_float(node: *const Node) -> bool;
    fn lilv_node_is_int(node: *const Node) -> bool;
    fn lilv_file_uri_parse(uri: *const c_char, hostname: *mut *mut c_char) -> *mut c_char;
    fn lilv_free(pointer: *mut c_void);
    fn lilv_plugins_begin(plugins: *const Plugins) -> *mut Iter;
    fn lilv_plugins_get(plugins: *const Plugins, iter: *mut Iter) -> *const Plugin;
    fn lilv_plugins_next(plugins: *const Plugins, iter: *mut Iter) -> *mut Iter;
    fn lilv_plugins_is_end(plugins: *const Plugins, iter: *mut Iter) -> bool;
    fn lilv_plugin_get_uri(plugin: *const Plugin) -> *const Node;
    fn lilv_plugin_get_name(plugin: *const Plugin) -> *mut Node;
    fn lilv_plugin_get_author_name(plugin: *const Plugin) -> *mut Node;
    fn lilv_plugin_get_class(plugin: *const Plugin) -> *const PluginClass;
    fn lilv_plugin_class_get_uri(class: *const PluginClass) -> *const Node;
    fn lilv_plugin_class_get_label(class: *const PluginClass) -> *const Node;
    fn lilv_plugin_class_get_parent_uri(class: *const PluginClass) -> *const Node;
    fn lilv_world_get_plugin_classes(world: *const World) -> *const PluginClasses;
    fn lilv_plugin_classes_get_by_uri(
        classes: *const PluginClasses,
        uri: *const Node,
    ) -> *const PluginClass;
    fn lilv_plugins_get_by_uri(plugins: *const Plugins, uri: *const Node) -> *const Plugin;
    fn lilv_plugin_get_bundle_uri(plugin: *const Plugin) -> *const Node;
    fn lilv_plugin_get_library_uri(plugin: *const Plugin) -> *const Node;
    fn lilv_plugin_get_num_ports(plugin: *const Plugin) -> u32;
    fn lilv_plugin_get_port_by_index(plugin: *const Plugin, index: u32) -> *const Port;
    fn lilv_plugin_get_uis(plugin: *const Plugin) -> *mut Uis;
    fn lilv_port_is_a(plugin: *const Plugin, port: *const Port, class: *const Node) -> bool;
    fn lilv_port_has_property(plugin: *const Plugin, port: *const Port, prop: *const Node) -> bool;
    fn lilv_port_supports_event(
        plugin: *const Plugin,
        port: *const Port,
        kind: *const Node,
    ) -> bool;
    fn lilv_port_get_symbol(plugin: *const Plugin, port: *const Port) -> *const Node;
    fn lilv_port_get_name(plugin: *const Plugin, port: *const Port) -> *mut Node;
    fn lilv_port_get_range(
        plugin: *const Plugin,
        port: *const Port,
        default: *mut *mut Node,
        minimum: *mut *mut Node,
        maximum: *mut *mut Node,
    );
    fn lilv_uis_begin(uis: *const Uis) -> *mut Iter;
    fn lilv_uis_get(uis: *const Uis, iter: *mut Iter) -> *const Ui;
    fn lilv_uis_next(uis: *const Uis, iter: *mut Iter) -> *mut Iter;
    fn lilv_uis_is_end(uis: *const Uis, iter: *mut Iter) -> bool;
    fn lilv_uis_free(uis: *mut Uis);
    fn lilv_ui_is_a(ui: *const Ui, class: *const Node) -> bool;
    fn lilv_ui_get_uri(ui: *const Ui) -> *const Node;
    fn lilv_ui_get_binary_uri(ui: *const Ui) -> *const Node;
    fn lilv_ui_get_bundle_uri(ui: *const Ui) -> *const Node;
    fn lilv_plugin_instantiate(
        plugin: *const Plugin,
        sample_rate: f64,
        features: *const *const super::Feature,
    ) -> *mut super::lilv_instance::RawInstance;
}

/// A node this code owns (`lilv_new_*` and the `get` calls documented as "must be freed").
struct Owned(NonNull<Node>);

impl Owned {
    fn take(node: *mut Node) -> Option<Self> {
        NonNull::new(node).map(Self)
    }

    fn as_ptr(&self) -> *const Node {
        self.0.as_ptr()
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the node is owned by this wrapper and not used afterwards.
        unsafe { lilv_node_free(self.0.as_ptr()) };
    }
}

/// The text of a node (URI or literal); empty for null.
fn text(node: *const Node) -> String {
    if node.is_null() {
        return String::new();
    }
    // SAFETY: `node` is a valid node; the string lives as long as the node.
    let chars = unsafe { lilv_node_as_string(node) };
    if chars.is_null() {
        return String::new();
    }
    // SAFETY: lilv returns NUL-terminated strings.
    unsafe { CStr::from_ptr(chars) }
        .to_string_lossy()
        .into_owned()
}

/// The number in a float or integer node.
fn number(node: Option<&Owned>) -> Option<f32> {
    let node = node?.as_ptr();
    // SAFETY: `node` is a valid node.
    unsafe {
        (lilv_node_is_float(node) || lilv_node_is_int(node)).then(|| lilv_node_as_float(node))
    }
}

/// The local path of a `file:` URI node; empty when it is not one.
fn file_path(node: *const Node) -> PathBuf {
    if node.is_null() {
        return PathBuf::new();
    }
    // SAFETY: `node` is a valid node; the string lives as long as the node.
    let uri = unsafe { lilv_node_as_string(node) };
    if uri.is_null() {
        return PathBuf::new();
    }
    // SAFETY: `uri` is NUL-terminated; a null hostname pointer is allowed.
    let parsed = unsafe { lilv_file_uri_parse(uri, core::ptr::null_mut()) };
    if parsed.is_null() {
        return PathBuf::new();
    }
    // SAFETY: lilv returns a NUL-terminated string that we free below.
    let path = unsafe { CStr::from_ptr(parsed) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: `parsed` was allocated by lilv and is not used afterwards.
    unsafe { lilv_free(parsed.cast::<c_void>()) };
    PathBuf::from(path)
}

/// The URI nodes the port reading compares against.
struct Uris {
    input: Owned,
    audio: Owned,
    control: Owned,
    cv: Owned,
    atom: Owned,
    midi_event: Owned,
    side_chain: Owned,
    x11_ui: Owned,
    optional: Owned,
}

/// A `lilv` world: the bundles loaded so far and their plugins.
pub struct LilvWorld {
    world: NonNull<World>,
    /// Freed in `drop`, before the world.
    uris: ManuallyDrop<Uris>,
    /// The plugin classes are loaded (see [`LilvWorld::load_classes`]).
    classes: bool,
    /// Held during every call into lilv that uses the loaded world: reading a plugin fills it
    /// in on first use, and nodes and libraries are counted in the world without a lock.
    calls: Mutex<()>,
}

impl std::fmt::Debug for LilvWorld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LilvWorld").finish_non_exhaustive()
    }
}

impl LilvWorld {
    /// An empty world; bundles are added with [`Lv2World::load`].
    pub fn new() -> Result<Self, PluginError> {
        let failed = || PluginError::LoadFailed("lilv world".to_owned());
        // SAFETY: plain constructor.
        let world = NonNull::new(unsafe { lilv_world_new() }).ok_or_else(failed)?;
        let uri = |text: &str| -> Option<Owned> {
            let text = CString::new(text).ok()?;
            // SAFETY: `world` is valid and `text` is NUL-terminated.
            Owned::take(unsafe { lilv_new_uri(world.as_ptr(), text.as_ptr()) })
        };
        let core = |name: &str| uri(&format!("{LV2_CORE}{name}"));
        let uris = (|| {
            Some(Uris {
                input: core("InputPort")?,
                audio: core("AudioPort")?,
                control: core("ControlPort")?,
                cv: core("CVPort")?,
                atom: uri(ATOM_PORT)?,
                midi_event: uri(MIDI_EVENT)?,
                side_chain: core("isSideChain")?,
                x11_ui: uri(X11_UI)?,
                optional: core("connectionOptional")?,
            })
        })();
        match uris {
            Some(uris) => Ok(Self {
                world,
                uris: ManuallyDrop::new(uris),
                classes: false,
                calls: Mutex::new(()),
            }),
            None => {
                // SAFETY: the world is not used afterwards; every node made from it is dropped.
                unsafe { lilv_world_free(world.as_ptr()) };
                Err(failed())
            }
        }
    }

    fn load_bundle(&mut self, bundle: &Path) {
        // A bundle URI ends with a slash.
        let mut path = bundle.to_string_lossy().into_owned();
        if !path.ends_with('/') {
            path.push('/');
        }
        let Ok(path) = CString::new(path) else {
            return;
        };
        // SAFETY: the world is valid, `path` is NUL-terminated, a null host means local.
        let node =
            unsafe { lilv_new_file_uri(self.world.as_ptr(), core::ptr::null(), path.as_ptr()) };
        if let Some(node) = Owned::take(node) {
            // SAFETY: valid world and bundle URI node.
            unsafe { lilv_world_load_bundle(self.world.as_ptr(), node.as_ptr()) };
        }
    }

    /// Loads the plugin classes once. A world that loads single bundles (instead of
    /// `lilv_world_load_all`) knows no classes, so every plugin would be a plain `lv2:Plugin`
    /// with an empty label: the classes and their labels come from the LV2 core specification
    /// bundle (`core.lv2`, data only), looked up in `paths`, then in the standard locations
    /// (`LV2_PATH` first), then in the platform's own locations (an `LV2_PATH` that lists only
    /// plugin folders still gets the system's specification).
    fn load_classes(&mut self, paths: &[PathBuf]) {
        if self.classes {
            return;
        }
        if let Some(core) = paths
            .iter()
            .cloned()
            .chain(default_search_paths())
            .chain(platform_search_paths())
            .map(|dir| {
                if is_bundle(&dir) {
                    dir
                } else {
                    dir.join("core.lv2")
                }
            })
            .find(|bundle| is_bundle(bundle) && bundle.ends_with("core.lv2"))
        {
            self.load_bundle(&core);
        }
        // SAFETY: valid world; both calls only read the statements loaded so far.
        unsafe {
            lilv_world_load_specifications(self.world.as_ptr());
            lilv_world_load_plugin_classes(self.world.as_ptr());
        }
        self.classes = true;
    }

    fn port(&self, plugin: *const Plugin, index: u32) -> Option<Lv2Port> {
        // SAFETY: `plugin` is a plugin of this world and `index` is below its port count.
        let port = unsafe { lilv_plugin_get_port_by_index(plugin, index) };
        if port.is_null() {
            return None;
        }
        let is_a = |class: &Owned| {
            // SAFETY: valid plugin, port and class node of this world.
            unsafe { lilv_port_is_a(plugin, port, class.as_ptr()) }
        };
        let kind = if is_a(&self.uris.audio) {
            Lv2PortKind::Audio
        } else if is_a(&self.uris.control) {
            Lv2PortKind::Control
        } else if is_a(&self.uris.cv) {
            Lv2PortKind::Cv
        } else if is_a(&self.uris.atom) {
            Lv2PortKind::Atom
        } else {
            return None;
        };
        // SAFETY: as above; the returned name node is owned and freed by `Owned`.
        let name = Owned::take(unsafe { lilv_port_get_name(plugin, port) });
        let range = (kind == Lv2PortKind::Control).then(|| {
            let (mut default, mut minimum, mut maximum) = (
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                core::ptr::null_mut(),
            );
            // SAFETY: as above; the three out pointers are writable and the nodes written
            // to them are owned by the caller.
            unsafe {
                lilv_port_get_range(
                    plugin,
                    port,
                    &raw mut default,
                    &raw mut minimum,
                    &raw mut maximum,
                );
            }
            let (default, minimum, maximum) = (
                Owned::take(default),
                Owned::take(minimum),
                Owned::take(maximum),
            );
            let minimum = number(minimum.as_ref()).unwrap_or(0.0);
            let maximum = number(maximum.as_ref()).unwrap_or(1.0);
            let default = number(default.as_ref()).unwrap_or(minimum);
            (minimum, maximum, default)
        });
        Some(Lv2Port {
            index,
            // SAFETY: as above; the symbol node belongs to the port.
            symbol: text(unsafe { lilv_port_get_symbol(plugin, port) }),
            name: name.as_ref().map(|n| text(n.as_ptr())).unwrap_or_default(),
            kind,
            input: is_a(&self.uris.input),
            // SAFETY: as above.
            side_chain: unsafe {
                lilv_port_has_property(plugin, port, self.uris.side_chain.as_ptr())
            },
            midi: kind == Lv2PortKind::Atom
                // SAFETY: as above.
                && unsafe { lilv_port_supports_event(plugin, port, self.uris.midi_event.as_ptr()) },
            range,
        })
    }

    /// The first port of the plugin `uri` that this host has no buffer for and that the plugin
    /// says it needs: such a plugin would read or write through an unset pointer.
    pub(crate) fn unusable_port(&self, uri: &str) -> Option<String> {
        let _calls = self.lock();
        let plugin = self.raw_plugin(uri)?;
        // SAFETY: a plugin of this world.
        let count = unsafe { lilv_plugin_get_num_ports(plugin) };
        (0..count).find_map(|index| {
            // SAFETY: `index` is below the plugin's port count; the property is a node of this
            // world.
            let (port, optional) = unsafe {
                let port = lilv_plugin_get_port_by_index(plugin, index);
                let optional = !port.is_null()
                    && lilv_port_has_property(plugin, port, self.uris.optional.as_ptr());
                (port, optional)
            };
            if optional || self.port(plugin, index).is_some() {
                return None;
            }
            Some(if port.is_null() {
                format!("#{index}")
            } else {
                // SAFETY: as above; the symbol node belongs to the port.
                text(unsafe { lilv_port_get_symbol(plugin, port) })
            })
        })
    }

    fn has_x11_ui(&self, plugin: *const Plugin) -> bool {
        // SAFETY: valid plugin; the returned collection is owned and freed below.
        let uis = unsafe { lilv_plugin_get_uis(plugin) };
        if uis.is_null() {
            return false;
        }
        let mut found = false;
        // SAFETY: iteration over the collection we own, with its own iterators.
        unsafe {
            let mut iter = lilv_uis_begin(uis);
            while !lilv_uis_is_end(uis, iter) {
                let ui = lilv_uis_get(uis, iter);
                if !ui.is_null() && lilv_ui_is_a(ui, self.uris.x11_ui.as_ptr()) {
                    found = true;
                    break;
                }
                iter = lilv_uis_next(uis, iter);
            }
            lilv_uis_free(uis);
        }
        found
    }

    /// The first X11 UI of the plugin with URI `uri`.
    pub(crate) fn x11_ui(&self, uri: &str) -> Option<super::x11_ui::X11UiInfo> {
        let _calls = self.lock();
        let plugin = self.raw_plugin(uri)?;
        // SAFETY: valid plugin; the returned collection is owned and freed below.
        let uis = unsafe { lilv_plugin_get_uis(plugin) };
        if uis.is_null() {
            return None;
        }
        let mut found = None;
        // SAFETY: iteration over the collection we own; the nodes live as long as it.
        unsafe {
            let mut iter = lilv_uis_begin(uis);
            while !lilv_uis_is_end(uis, iter) {
                let ui = lilv_uis_get(uis, iter);
                if !ui.is_null() && lilv_ui_is_a(ui, self.uris.x11_ui.as_ptr()) {
                    found = Some(super::x11_ui::X11UiInfo {
                        uri: text(lilv_ui_get_uri(ui)),
                        binary: file_path(lilv_ui_get_binary_uri(ui)),
                        bundle: file_path(lilv_ui_get_bundle_uri(ui)),
                    });
                    break;
                }
                iter = lilv_uis_next(uis, iter);
            }
            lilv_uis_free(uis);
        }
        found.filter(|ui| !ui.uri.is_empty() && ui.binary.is_file())
    }

    /// URIs of the classes above `class`, nearest first (at most 32: a guard against a cycle in
    /// broken data).
    fn class_parents(&self, class: *const PluginClass) -> Vec<String> {
        let mut parents = Vec::new();
        // SAFETY: the class collection belongs to the world and lives as long as it.
        let classes = unsafe { lilv_world_get_plugin_classes(self.world.as_ptr()) };
        let mut class = class;
        while !class.is_null() && !classes.is_null() && parents.len() < 32 {
            // SAFETY: `class` is a class of this world; the parent node belongs to it.
            let parent = unsafe { lilv_plugin_class_get_parent_uri(class) };
            if parent.is_null() {
                break;
            }
            let uri = text(parent);
            if uri.is_empty() || parents.contains(&uri) {
                break;
            }
            parents.push(uri);
            // SAFETY: valid collection and URI node of this world.
            class = unsafe { lilv_plugin_classes_get_by_uri(classes, parent) };
        }
        parents
    }

    /// Creates an instance of the plugin with URI `uri` at `sample_rate` with `features`
    /// (a null-terminated list, see [`super::lilv_instance::feature_list`]). Null when the
    /// plugin is unknown or refuses.
    ///
    /// # Safety
    /// Every feature record and the data it points at must outlive the instance; the world
    /// must outlive it too.
    pub(crate) unsafe fn instantiate_raw(
        &self,
        uri: &str,
        sample_rate: f64,
        features: &[*const super::Feature],
    ) -> *mut super::lilv_instance::RawInstance {
        let _calls = self.lock();
        let Some(plugin) = self.raw_plugin(uri) else {
            return core::ptr::null_mut();
        };
        // SAFETY: a plugin of this world; the feature list ends with null (caller's contract).
        unsafe { lilv_plugin_instantiate(plugin, sample_rate, features.as_ptr()) }
    }

    /// Held during the calls into lilv that [`super::lilv_instance`] makes with
    /// [`LilvWorld::raw_world`] or with an instance; the methods of this type take it themselves.
    pub(crate) fn lock(&self) -> MutexGuard<'_, ()> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The `LilvWorld` pointer, for the state calls of [`super::lilv_instance`].
    pub(crate) fn raw_world(&self) -> *mut c_void {
        self.world.as_ptr().cast()
    }

    /// Calls `f` with a `LilvNode` for the URI `uri`, freed after `f` returns; `None` when
    /// the text is not a valid URI string. The caller holds [`LilvWorld::lock`].
    pub(crate) fn with_uri_node<R>(
        &self,
        uri: &str,
        f: impl FnOnce(*const c_void) -> R,
    ) -> Option<R> {
        let text = CString::new(uri).ok()?;
        // SAFETY: valid world and NUL-terminated text; the node is owned by `Owned`.
        let node = Owned::take(unsafe { lilv_new_uri(self.world.as_ptr(), text.as_ptr()) })?;
        Some(f(node.as_ptr().cast::<c_void>()))
    }

    /// The `LilvPlugin` with URI `uri`, valid while the world lives.
    pub(crate) fn raw_plugin_ptr(&self, uri: &str) -> Option<*const c_void> {
        let _calls = self.lock();
        self.raw_plugin(uri).map(|p| p.cast::<c_void>())
    }

    fn raw_plugin(&self, uri: &str) -> Option<*const Plugin> {
        let text = CString::new(uri).ok()?;
        // SAFETY: valid world and NUL-terminated text; the node is owned by `Owned`.
        let node = Owned::take(unsafe { lilv_new_uri(self.world.as_ptr(), text.as_ptr()) })?;
        // SAFETY: the plugin collection belongs to the world; the plugin it yields is valid
        // while the world lives.
        let plugin = unsafe {
            let plugins = lilv_world_get_all_plugins(self.world.as_ptr());
            if plugins.is_null() {
                return None;
            }
            lilv_plugins_get_by_uri(plugins, node.as_ptr())
        };
        (!plugin.is_null()).then_some(plugin)
    }

    /// The plugin with URI `uri`, if a loaded bundle declares it.
    pub fn plugin(&self, uri: &str) -> Option<Lv2PluginInfo> {
        let _calls = self.lock();
        self.raw_plugin(uri).map(|plugin| self.info(plugin))
    }

    /// The URIs of every plugin found so far.
    pub fn uris(&self) -> Vec<String> {
        let _calls = self.lock();
        let mut out = Vec::new();
        // SAFETY: as in `plugins`; the URI node belongs to the plugin.
        unsafe {
            let plugins = lilv_world_get_all_plugins(self.world.as_ptr());
            if plugins.is_null() {
                return out;
            }
            let mut iter = lilv_plugins_begin(plugins);
            while !lilv_plugins_is_end(plugins, iter) {
                let plugin = lilv_plugins_get(plugins, iter);
                if !plugin.is_null() {
                    out.push(text(lilv_plugin_get_uri(plugin)));
                }
                iter = lilv_plugins_next(plugins, iter);
            }
        }
        out
    }

    fn info(&self, plugin: *const Plugin) -> Lv2PluginInfo {
        // SAFETY: `plugin` is a plugin of this world; nodes documented as owned by the caller
        // go through `Owned`, the others belong to the plugin.
        unsafe {
            let name = Owned::take(lilv_plugin_get_name(plugin));
            let vendor = Owned::take(lilv_plugin_get_author_name(plugin));
            let class = lilv_plugin_get_class(plugin);
            let (class_uri, class_label) = if class.is_null() {
                (String::new(), String::new())
            } else {
                (
                    text(lilv_plugin_class_get_uri(class)),
                    text(lilv_plugin_class_get_label(class)),
                )
            };
            let class_parents = self.class_parents(class);
            let ports = (0..lilv_plugin_get_num_ports(plugin))
                .filter_map(|index| self.port(plugin, index))
                .collect();
            Lv2PluginInfo {
                uri: text(lilv_plugin_get_uri(plugin)),
                name: name.as_ref().map(|n| text(n.as_ptr())).unwrap_or_default(),
                vendor: vendor
                    .as_ref()
                    .map(|n| text(n.as_ptr()))
                    .unwrap_or_default(),
                class_uri,
                class_label,
                class_parents,
                bundle: file_path(lilv_plugin_get_bundle_uri(plugin)),
                binary: file_path(lilv_plugin_get_library_uri(plugin)),
                has_ui: self.has_x11_ui(plugin),
                ports,
            }
        }
    }
}

impl Lv2World for LilvWorld {
    /// Loads every path that is a bundle, and the bundles directly inside the other folders.
    fn load(&mut self, paths: &[PathBuf]) -> Result<(), PluginError> {
        for path in paths {
            if is_bundle(path) {
                self.load_bundle(path);
            } else if let Ok(entries) = std::fs::read_dir(path) {
                let mut bundles: Vec<PathBuf> = entries
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| is_bundle(p))
                    .collect();
                bundles.sort();
                for bundle in bundles {
                    self.load_bundle(&bundle);
                }
            }
        }
        self.load_classes(paths);
        Ok(())
    }

    fn plugins(&self) -> Vec<Lv2PluginInfo> {
        let _calls = self.lock();
        let mut out = Vec::new();
        // SAFETY: the collection belongs to the world and is iterated with its own iterators;
        // every plugin pointer it yields is valid while the world lives.
        unsafe {
            let plugins = lilv_world_get_all_plugins(self.world.as_ptr());
            if plugins.is_null() {
                return out;
            }
            let mut iter = lilv_plugins_begin(plugins);
            while !lilv_plugins_is_end(plugins, iter) {
                let plugin = lilv_plugins_get(plugins, iter);
                if !plugin.is_null() {
                    out.push(self.info(plugin));
                }
                iter = lilv_plugins_next(plugins, iter);
            }
        }
        out
    }
}

// SAFETY: lilv keeps no thread-bound state.
unsafe impl Send for LilvWorld {}
// SAFETY: every shared call into the world holds `calls`; loading takes `&mut self`.
unsafe impl Sync for LilvWorld {}

impl Drop for LilvWorld {
    fn drop(&mut self) {
        // SAFETY: the URI nodes are dropped exactly once, here, before the world they were made
        // from; neither is used afterwards.
        unsafe {
            ManuallyDrop::drop(&mut self.uris);
            lilv_world_free(self.world.as_ptr());
        }
    }
}
