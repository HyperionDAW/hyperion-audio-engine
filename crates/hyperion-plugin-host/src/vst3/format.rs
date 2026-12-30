//! [`PluginFormat`] implementation for VST3.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use hyperion_core::BusLayout;
use vst3::ComWrapper;

use super::buses;
use super::controller::Vst3Controller;
use super::factory::{self, FactoryInfo, Vst3ClassInfo};
use super::host::{EditReceiver, EditShared, HostServices, lock};
use super::instance::Vst3Core;
use super::module::Vst3Module;
use super::processor::Vst3Processor;
use super::util::{tuid_from_hex, tuid_to_hex};
use crate::legacy::{self, CatalogueEntry};
use crate::{
    InstantiateConfig, PluginCategory, PluginDescriptor, PluginError, PluginFormat,
    PluginFormatKind, PluginInstance,
};

/// Capacity of the parameter queues between the two halves of an instance.
const PARAM_QUEUE_CAPACITY: usize = 4096;

/// The VST3 plugin format: module loading, scanning and instantiation.
pub struct Vst3Format {
    host: ComWrapper<HostServices>,
    modules: Mutex<HashMap<PathBuf, Weak<Vst3Module>>>,
}

impl core::fmt::Debug for Vst3Format {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Vst3Format").finish_non_exhaustive()
    }
}

impl Default for Vst3Format {
    fn default() -> Self {
        Self::new()
    }
}

/// Category from VST3 sub-categories and the bus layout.
fn category(class: &Vst3ClassInfo, layout: &BusLayout) -> PluginCategory {
    let sub = class.sub_categories.to_lowercase();
    if class.is_instrument() {
        PluginCategory::Instrument
    } else if sub.contains("analyzer") {
        PluginCategory::Analyzer
    } else if layout.inputs.is_empty() && layout.outputs.is_empty() {
        PluginCategory::NoteEffect
    } else if sub.contains("fx") {
        PluginCategory::Effect
    } else {
        PluginCategory::Other
    }
}

/// Channel totals `(inputs, outputs)` of a class that was not instantiated, from its
/// sub-categories: an instrument has no input, `Mono` means one channel each way, everything
/// else is stereo. The real totals are known once the plug-in is instantiated.
fn probe_channels(sub_categories: &str) -> (i32, i32) {
    let has = |word: &str| {
        sub_categories
            .split('|')
            .any(|part| part.trim().eq_ignore_ascii_case(word))
    };
    let width = if has("Mono") { 1 } else { 2 };
    if has("Instrument") {
        (0, width)
    } else {
        (width, width)
    }
}

/// How many class instances of one module a scan worker keeps alive until it has answered.
const DEFERRED_INSTANCES: usize = 4;

impl Vst3Format {
    /// Creates the format with its host context.
    pub fn new() -> Self {
        Self {
            host: ComWrapper::new(HostServices),
            modules: Mutex::new(HashMap::new()),
        }
    }

    /// Loads (or reuses) the module at `path`.
    pub fn module(&self, path: &Path) -> Result<Arc<Vst3Module>, PluginError> {
        let key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if let Some(module) = super::module::held_module(&key) {
            return Ok(module);
        }
        let mut modules = lock(&self.modules);
        if let Some(module) = modules.get(&key).and_then(Weak::upgrade) {
            return Ok(module);
        }
        modules.retain(|_, m| m.strong_count() > 0);
        let module = Arc::new(Vst3Module::load(path)?);
        modules.insert(key, Arc::downgrade(&module));
        Ok(module)
    }

    /// Factory information and classes of the module at `path`.
    pub fn classes(&self, path: &Path) -> Result<(FactoryInfo, Vec<Vst3ClassInfo>), PluginError> {
        let module = self.module(path)?;
        module.guarded("factory listing", || {
            factory::enumerate(module.factory(), &self.host)
        })
    }

    /// The module's ARA factory (ARA 2 discovery), `Ok(None)` when the module lists no ARA main
    /// factory class. Reads the factory record only; nothing is initialised.
    pub fn ara_factory(
        &self,
        path: &Path,
    ) -> Result<Option<crate::ara::AraFactoryInfo>, PluginError> {
        let module = self.module(path)?;
        let (_, classes) = module.guarded("factory listing", || {
            factory::enumerate(module.factory(), &self.host)
        })?;
        super::ara::read_main_factory(&module, &classes)
    }

    /// Creates an ARA document controller called `name` from the module's ARA factory
    /// (`None` when the module has no ARA main factory class). The document keeps the module
    /// loaded.
    pub fn ara_document(
        &self,
        path: &Path,
        name: &str,
    ) -> Result<Option<crate::ara::AraDocument>, PluginError> {
        let module = self.module(path)?;
        let (_, classes) = module.guarded("factory listing", || {
            factory::enumerate(module.factory(), &self.host)
        })?;
        let Some(record) = super::ara::main_factory_record(&module, &classes)? else {
            return Ok(None);
        };
        // SAFETY: the record belongs to `module`, which the document keeps loaded.
        unsafe { crate::ara::AraDocument::create(record, module, name) }
            .map(Some)
            .map_err(|e| PluginError::LoadFailed(format!("{}: {e}", path.display())))
    }

    fn descriptor(
        class: &Vst3ClassInfo,
        path: &Path,
        layout: BusLayout,
        has_editor: bool,
    ) -> PluginDescriptor {
        PluginDescriptor {
            format: PluginFormatKind::Vst3,
            id: tuid_to_hex(&class.cid),
            name: class.name.clone(),
            vendor: class.vendor.clone(),
            version: class.version.clone(),
            category: category(class, &layout),
            sub_categories: class
                .sub_categories
                .split('|')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect(),
            path: path.to_path_buf(),
            layout,
            has_editor,
            sdk_version: class.sdk_version.clone(),
        }
    }

    /// Catalogue entries for the module at `path`, as the legacy scanner produced them: one per
    /// audio class with a distinct trimmed name (case-insensitive), manufacturer from the factory
    /// (class vendor as fallback), category = sub-categories (class category for version-1
    /// factories), channel totals of the default-active buses, legacy uid hashes. Classes that
    /// fail to initialise are skipped. Runs in the scanner process.
    pub fn catalogue_entries(&self, path: &Path) -> Result<Vec<CatalogueEntry>, PluginError> {
        self.catalogue_entries_timed(path, false, &mut crate::scan::ScanTiming::default())
    }

    /// [`Vst3Format::catalogue_entries`] that also notes in `timing` how long the module
    /// load, the factory listing and the class instances took.
    ///
    /// With `probe`, no class is instantiated: the entries come from the factory alone and the
    /// channel totals are the usual ones for the class's sub-categories (instrument: no input;
    /// `Mono`: one channel; otherwise stereo) instead of the totals of its default-active buses.
    pub fn catalogue_entries_timed(
        &self,
        path: &Path,
        probe: bool,
        timing: &mut crate::scan::ScanTiming,
    ) -> Result<Vec<CatalogueEntry>, PluginError> {
        let clock = std::time::Instant::now();
        crate::scan::scan_phase("module load");
        let module = self.module(path)?;
        timing.load = clock.elapsed();
        let clock = std::time::Instant::now();
        crate::scan::scan_phase("factory listing");
        let (factory_info, classes) = module.guarded("factory listing", || {
            factory::enumerate(module.factory(), &self.host)
        })?;
        timing.factory = clock.elapsed();
        let file = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let file_time = legacy::modified_ms(path);
        let now = legacy::millis_since_epoch(std::time::SystemTime::now());
        let mut names = std::collections::HashSet::new();
        let mut out = Vec::new();
        // Instances whose release waits until the worker has answered. A shell with hundreds
        // of classes cannot keep them all alive (one such shell died that way), so beyond a
        // few the instances are released one by one, as the legacy scanner did.
        let mut kept = 0_usize;
        // Why a class could not be made: reported when that leaves no type at all (a plug-in
        // whose licence or content check fails on a cold load would otherwise read as a module
        // with no audio class).
        let mut refused: Option<String> = None;
        for class in classes.iter().filter(|c| c.is_audio_module()) {
            let name = class.name.trim();
            // One entry per name: a second class with the same trimmed name (any case) is skipped.
            if !names.insert(name.to_lowercase()) {
                continue;
            }
            let channels = if probe {
                probe_channels(&class.sub_categories)
            } else {
                let clock = std::time::Instant::now();
                crate::scan::scan_phase("class instance");
                let created = Vst3Core::create(Arc::clone(&module), class, &self.host, None);
                timing.instantiate += clock.elapsed();
                let core = match created {
                    Ok(core) => core,
                    Err(error) => {
                        refused
                            .get_or_insert_with(|| format!("{name} could not be created: {error}"));
                        continue;
                    }
                };
                let clock = std::time::Instant::now();
                crate::scan::scan_phase("bus query");
                let set = core.creating(class, "reading the buses", || {
                    buses::query_buses(&core.component, &core.audio)
                });
                timing.buses += clock.elapsed();
                let set = match set {
                    Ok(set) => set,
                    Err(error) => {
                        refused.get_or_insert_with(|| format!("{name} could not be read: {error}"));
                        continue;
                    }
                };
                let clock = std::time::Instant::now();
                crate::scan::scan_phase("instance release");
                if crate::scan::leaves_without_teardown() && kept < DEFERRED_INSTANCES {
                    // Released after the worker's answer is written.
                    kept += 1;
                    crate::scan::defer_teardown(Box::new(core));
                } else {
                    drop(core);
                }
                timing.release += clock.elapsed();
                (
                    default_active_channels(&set.inputs),
                    default_active_channels(&set.outputs),
                )
            };
            let location = file.to_string_lossy();
            let stamps = (file_time, now);
            out.extend(catalogue_entry(
                class,
                &factory_info,
                &location,
                channels,
                stamps,
            ));
        }
        // ARA 2: a module with an ARA main factory class offers ARA for its audio classes
        // (1.x never set this flag; the processor-to-factory match happens when binding).
        if super::ara::main_factory_class(&classes).is_some() {
            for entry in &mut out {
                entry.ara = true;
            }
        }
        crate::scan::scan_phase("module unload");
        if let (true, Some(refused)) = (out.is_empty(), refused) {
            return Err(PluginError::LoadFailed(refused));
        }
        Ok(out)
    }

    /// The class id (descriptor id format) a catalogue or project entry names, read from the
    /// bundle's `Contents/Resources/moduleinfo.json` without loading the module, with the rule of
    /// [`descriptor_for_legacy`](Self::descriptor_for_legacy). `None` when the entry is not a
    /// bundle with module info or the module info names no such audio class.
    #[must_use]
    pub fn legacy_class_id_unloaded(&self, entry: &CatalogueEntry) -> Option<String> {
        let info = Path::new(&entry.location)
            .join("Contents")
            .join("Resources")
            .join("moduleinfo.json");
        let text = std::fs::read_to_string(info).ok()?;
        class_id_in_module_info(&text, entry)
    }

    /// The class id a catalogue or project entry names: from the module info when the bundle
    /// has it ([`legacy_class_id_unloaded`](Self::legacy_class_id_unloaded)), else by loading the
    /// module and enumerating its factory, without creating an instance (main thread).
    pub fn legacy_class_id(&self, entry: &CatalogueEntry) -> Result<String, PluginError> {
        if let Some(id) = self.legacy_class_id_unloaded(entry) {
            return Ok(id);
        }
        let module = self.module(Path::new(&entry.location))?;
        let (_, classes) = module.guarded("factory listing", || {
            factory::enumerate(module.factory(), &self.host)
        })?;
        classes
            .iter()
            .filter(|c| c.is_audio_module())
            .find(|c| {
                c.name.trim() == entry.name
                    && (c.class_uid() == entry.class_uid || c.older_uid() == entry.older_uid)
            })
            .map(|c| tuid_to_hex(&c.cid))
            .ok_or_else(|| PluginError::NotFound(entry.slot_identifier()))
    }

    /// Instantiates the class a catalogue or project entry names
    /// ([`legacy_class_id`](Self::legacy_class_id)) with one creation of it, as
    /// [`instantiate_class`](Self::instantiate_class) does; the module is loaded once for the
    /// lookup and the creation (main thread).
    pub fn instantiate_legacy(
        &self,
        entry: &CatalogueEntry,
        config: &InstantiateConfig,
    ) -> Result<PluginInstance, PluginError> {
        let path = Path::new(&entry.location);
        // Held across both steps: the module cache keeps only weak references.
        let _module = self.module(path)?;
        let id = self.legacy_class_id(entry)?;
        self.instantiate_class(path, &id, config)
    }

    /// Resolves a catalogue or project entry to its class, with the legacy rule: an audio class
    /// whose trimmed name equals the entry name and whose `uniqueId` or `uid` matches.
    /// The returned descriptor carries the class's default layout and can be instantiated.
    pub fn descriptor_for_legacy(
        &self,
        entry: &CatalogueEntry,
    ) -> Result<PluginDescriptor, PluginError> {
        let path = Path::new(&entry.location);
        let module = self.module(path)?;
        let (_, classes) = module.guarded("factory listing", || {
            factory::enumerate(module.factory(), &self.host)
        })?;
        let class = classes
            .iter()
            .filter(|c| c.is_audio_module())
            .find(|c| {
                c.name.trim() == entry.name
                    && (c.class_uid() == entry.class_uid || c.older_uid() == entry.older_uid)
            })
            .ok_or_else(|| PluginError::NotFound(entry.slot_identifier()))?;
        let core = Vst3Core::create(Arc::clone(&module), class, &self.host, None)?;
        let set = core.creating(class, "reading the buses", || {
            buses::query_buses(&core.component, &core.audio)
        })?;
        let layout = buses::described_layout(&set);
        let has_editor = core.controller.is_some();
        drop(core);
        Ok(Self::descriptor(class, path, layout, has_editor))
    }
}

/// The class of `entry` in a module info document (`moduleinfo.json`): an audio module class
/// with the entry's trimmed name whose legacy `uniqueId` or `uid` matches. The CID
/// text is tried as written and with the COM byte order of the first eight bytes, so either
/// convention of the writer resolves to the class id in memory order.
fn class_id_in_module_info(text: &str, entry: &CatalogueEntry) -> Option<String> {
    let root: serde_json::Value = serde_json::from_str(text).ok()?;
    let classes = root.get("Classes")?.as_array()?;
    classes.iter().find_map(|class| {
        let field = |name: &str| class.get(name).and_then(serde_json::Value::as_str);
        if !field("Category")?.eq_ignore_ascii_case("Audio Module Class")
            || field("Name")?.trim() != entry.name
        {
            return None;
        }
        let written: [u8; 16] = tuid_from_hex(field("CID")?)?.map(|c| c.to_ne_bytes()[0]);
        let mut swapped = written;
        swapped[..4].reverse();
        swapped.swap(4, 5);
        swapped.swap(6, 7);
        [written, swapped].into_iter().find_map(|cid| {
            (legacy::catalogue_entry::vst3_class_uid(&cid) == entry.class_uid
                || legacy::catalogue_entry::vst3_older_uid(&cid) == entry.older_uid)
                .then(|| cid.iter().map(|b| format!("{b:02X}")).collect())
        })
    })
}

/// The ARA binding step of an instantiation: the initialized plug-in object and its activation
/// flag.
type BindFn<'a> = dyn FnMut(*mut std::ffi::c_void, &Arc<std::sync::atomic::AtomicBool>) -> Result<(), PluginError>
    + 'a;

impl PluginFormat for Vst3Format {
    fn kind(&self) -> PluginFormatKind {
        PluginFormatKind::Vst3
    }

    fn default_search_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        #[cfg(target_os = "windows")]
        {
            let common = std::env::var_os("CommonProgramFiles").map_or_else(
                || PathBuf::from(r"C:\Program Files\Common Files"),
                PathBuf::from,
            );
            paths.push(common.join("VST3"));
            if let Some(local) = std::env::var_os("LOCALAPPDATA") {
                paths.push(
                    PathBuf::from(local)
                        .join("Programs")
                        .join("Common")
                        .join("VST3"),
                );
            }
        }
        #[cfg(target_os = "macos")]
        {
            if let Some(home) = std::env::var_os("HOME") {
                paths.push(PathBuf::from(home).join("Library/Audio/Plug-Ins/VST3"));
            }
            paths.push(PathBuf::from("/Library/Audio/Plug-Ins/VST3"));
        }
        #[cfg(target_os = "linux")]
        {
            if let Some(home) = std::env::var_os("HOME") {
                paths.push(PathBuf::from(home).join(".vst3"));
            }
            paths.push(PathBuf::from("/usr/lib/vst3"));
            paths.push(PathBuf::from("/usr/local/lib/vst3"));
        }
        paths
    }

    fn is_plugin_path(&self, path: &Path) -> bool {
        path.extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("vst3"))
    }

    fn scan(&self, path: &Path) -> Result<Vec<PluginDescriptor>, PluginError> {
        let module = self.module(path)?;
        let step = crate::load_timing::step("factory enumerate");
        let (_, classes) = module.guarded("factory listing", || {
            factory::enumerate(module.factory(), &self.host)
        })?;
        drop(step);
        let mut out = Vec::new();
        for class in classes.iter().filter(|c| c.is_audio_module()) {
            let core = Vst3Core::create(Arc::clone(&module), class, &self.host, None)?;
            let step = crate::load_timing::step("buses query");
            let set = core.creating(class, "reading the buses", || {
                buses::query_buses(&core.component, &core.audio)
            })?;
            let layout = buses::described_layout(&set);
            let has_editor = core.controller.is_some();
            drop(step);
            drop(core);
            out.push(Self::descriptor(class, path, layout, has_editor));
        }
        Ok(out)
    }

    fn instantiate(
        &self,
        descriptor: &PluginDescriptor,
        config: &InstantiateConfig,
    ) -> Result<PluginInstance, PluginError> {
        self.instantiate_with(
            &descriptor.path,
            &descriptor.id,
            Some(descriptor),
            config,
            None,
        )
    }
}

impl Vst3Format {
    /// Instantiates class `id` (hex class id) of the module at `path` without a descriptor from
    /// [`PluginFormat::scan`]: the instance's descriptor is built from the class and this
    /// instance's buses exactly as `scan` builds it (layout before negotiation for the
    /// category), then carries the negotiated layout as [`PluginFormat::instantiate`] does. The
    /// class is created once, where a scan followed by `instantiate` creates it twice (and
    /// every other audio class of the module once).
    pub fn instantiate_class(
        &self,
        path: &Path,
        id: &str,
        config: &InstantiateConfig,
    ) -> Result<PluginInstance, PluginError> {
        self.instantiate_with(path, id, None, config, None)
    }

    /// [`PluginFormat::instantiate`] for an ARA plug-in bound to `document` with `roles`: the
    /// processor class is bound right after it is created and initialized, before its buses are
    /// set and before it processes (`IPlugInEntryPoint2::bindToDocumentControllerWithRoles`).
    /// The document must come from the same module (`Self::ara_document`). When the instance
    /// cannot be completed the binding is undone. Drop the instance before the document: a
    /// document dropped first leaves its controller alive for the instance.
    pub fn instantiate_ara(
        &self,
        descriptor: &PluginDescriptor,
        config: &InstantiateConfig,
        document: &mut crate::ara::AraDocument,
        roles: crate::ara::AraRoles,
    ) -> Result<(PluginInstance, crate::ara::AraBindingId), PluginError> {
        let mut bound = None;
        let mut bind = |component: *mut std::ffi::c_void,
                        active: &Arc<std::sync::atomic::AtomicBool>|
         -> Result<(), PluginError> {
            // SAFETY: `component` is the live, initialized plug-in object of this call.
            let id =
                unsafe { document.bind_vst3_watched(component, roles, Some(Arc::clone(active))) }
                    .map_err(|e| PluginError::Rejected(format!("ARA binding: {e}")))?;
            bound = Some(id);
            Ok(())
        };
        let made = self.instantiate_with(
            &descriptor.path,
            &descriptor.id,
            Some(descriptor),
            config,
            Some(&mut bind),
        );
        match (made, bound) {
            (Ok(instance), Some(id)) => Ok((instance, id)),
            (made, bound) => {
                if let Some(id) = bound {
                    let _ = document.unbind(id);
                }
                Err(made
                    .err()
                    .unwrap_or_else(|| PluginError::Rejected("ARA binding did not run".into())))
            }
        }
    }

    /// [`PluginFormat::instantiate`] with the given descriptor, or with the one `scan` would
    /// give when `None`. `bind` gets the initialized plug-in object and its activation flag.
    fn instantiate_with(
        &self,
        path: &Path,
        id: &str,
        given: Option<&PluginDescriptor>,
        config: &InstantiateConfig,
        bind: Option<&mut BindFn<'_>>,
    ) -> Result<PluginInstance, PluginError> {
        let _inside = crate::crash_marker::inside(
            crate::PluginFormatKind::Vst3,
            path,
            given.map_or("", |d| d.name.as_str()),
        );
        let step = crate::load_timing::step("module (cached or loaded)");
        let module = self.module(path)?;
        drop(step);
        let step = crate::load_timing::step("shield install");
        // A module may install its own fault handlers when it loads: chain them (POSIX).
        crate::shield::install();
        drop(step);
        let step = crate::load_timing::step("factory enumerate");
        let (_, classes) = module.guarded("factory listing", || {
            factory::enumerate(module.factory(), &self.host)
        })?;
        drop(step);
        let cid = tuid_from_hex(id)
            .ok_or_else(|| PluginError::NotFound(format!("bad VST3 class id {id}")))?;
        let class = classes
            .into_iter()
            .find(|c| c.is_audio_module() && c.cid == cid)
            .ok_or_else(|| PluginError::NotFound(id.to_owned()))?;

        let (to_processor, from_controller) = hyperion_rt::spsc::channel(PARAM_QUEUE_CAPACITY);
        let (to_controller, from_processor) = hyperion_rt::spsc::channel(PARAM_QUEUE_CAPACITY);
        let shared = Arc::new(EditShared::new(to_processor));
        let handler = ComWrapper::new(EditReceiver {
            shared: Arc::clone(&shared),
        });
        let kept = Arc::clone(&module);
        let core = Vst3Core::create(module, &class, &self.host, Some(handler))?;
        // Instantiated once: the module stays loaded for the session.
        super::module::hold_until_shutdown(
            &path.canonicalize().unwrap_or_else(|_| path.to_path_buf()),
            &kept,
        );
        drop(kept);
        if let Some(bind) = bind {
            bind(core.component.as_ptr().cast(), &core.active)?;
        }

        let step = crate::load_timing::step("buses query+negotiate");
        let mut set = core.creating(&class, "reading the buses", || {
            buses::query_buses(&core.component, &core.audio)
        })?;
        let described = match given {
            Some(descriptor) => descriptor.clone(),
            // As `scan` describes the class: its buses before negotiation.
            None => {
                let layout = buses::described_layout(&set);
                Self::descriptor(&class, path, layout, core.controller.is_some())
            }
        };
        let instrument = described.category == PluginCategory::Instrument || class.is_instrument();
        let applied = core.creating(&class, "setting the bus layout", || {
            buses::negotiate(
                &core.component,
                &core.audio,
                &mut set,
                instrument,
                config.layout.as_ref(),
                config.all_output_buses,
            )
        })?;
        if !applied {
            return Err(PluginError::Rejected("bus layout not supported".into()));
        }
        drop(step);
        let disabled_outputs = buses::disabled_outputs(&set);
        let declared_outputs = buses::declared_outputs(&set);
        let (layout, _, _) = buses::core_layout(&set);
        let mut descriptor = described;
        descriptor.layout = layout;
        descriptor.has_editor = core.controller.is_some();

        let core = Arc::new(core);
        let step = crate::load_timing::step("controller wrapper (params)");
        let mut controller =
            Vst3Controller::new(Arc::clone(&core), descriptor, shared, from_processor);
        // A fault while the controller half read the parameters.
        core.creating(&class, "reading the parameters", || ())?;
        controller.disabled_outputs = disabled_outputs;
        controller.declared_outputs = declared_outputs;
        controller.event_inputs = set.event_inputs;
        controller.event_outputs = set.event_outputs;
        let param_count = controller_param_count(&controller);
        drop(step);
        let step = crate::load_timing::step("processor wrapper");
        let processor = Vst3Processor::new(core, set, param_count, from_controller, to_controller);
        drop(step);
        Ok(PluginInstance {
            processor: Box::new(processor),
            controller: Box::new(controller),
        })
    }
}

fn controller_param_count(controller: &Vst3Controller) -> usize {
    use crate::PluginController as _;
    controller.params().len()
}

/// Channels summed over the buses that are active by default.
fn default_active_channels(list: &[buses::AudioBus]) -> i32 {
    let total: u32 = list
        .iter()
        .filter(|b| b.default_active)
        .map(|b| b.default_arrangement.count_ones())
        .sum();
    i32::try_from(total).unwrap_or(i32::MAX)
}

/// The catalogue entry of one audio class; the field rules match 1.x catalogue entries, so old
/// `plugin_database.xml` files and project references keep resolving:
///
/// | field | source |
/// |---|---|
/// | name, descriptive name | class name, trimmed |
/// | manufacturer | factory vendor, else class vendor (trimmed) |
/// | category | sub-categories, else class category (trimmed) |
/// | instrument | category contains `instrument` (any case) |
/// | version | class version, trimmed |
/// | `uniqueId`, `uid` | class id hashes ([`Vst3ClassInfo::class_uid`]) |
/// | channels | `(inputs, outputs)` as measured by the caller |
/// | times | `(file modified, scanned)` in ms |
///
/// `None` when the uid hash is 0: such entries were never written. Pinned by
/// `tests/legacy_scan.rs` `worker_lists_every_audio_class_in_the_legacy_format` and
/// `legacy_entries_resolve_to_instantiable_classes`.
fn catalogue_entry(
    class: &Vst3ClassInfo,
    factory: &FactoryInfo,
    location: &str,
    (inputs, outputs): (i32, i32),
    (file_time_ms, scanned_ms): (i64, i64),
) -> Option<CatalogueEntry> {
    // Entries whose class-id hash is 0 never appeared in a 1.x catalogue.
    let class_uid = class.class_uid();
    if class_uid == 0 {
        return None;
    }
    let mut entry = CatalogueEntry {
        format: legacy::format_name(PluginFormatKind::Vst3).to_owned(),
        location: location.to_owned(),
        class_uid,
        older_uid: class.older_uid(),
        inputs,
        outputs,
        file_time_ms,
        scanned_ms,
        ..CatalogueEntry::default()
    };
    entry.name = class.name.trim().to_owned();
    entry.display_name.clone_from(&entry.name);
    entry.version = class.version.trim().to_owned();
    entry.vendor = first_non_blank(&[&factory.vendor, &class.vendor]);
    entry.category = first_non_blank(&[&class.sub_categories, &class.category]);
    entry.instrument = entry.category.to_lowercase().contains("instrument");
    Some(entry)
}

/// The first text of `candidates` that is not blank, trimmed; empty when all are blank.
fn first_non_blank(candidates: &[&str]) -> String {
    candidates
        .iter()
        .map(|text| text.trim())
        .find(|text| !text.is_empty())
        .unwrap_or_default()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_entries_follow_the_1x_field_rules() {
        let class = Vst3ClassInfo {
            cid: [7; 16],
            index: 0,
            name: "  Big Synth ".into(),
            category: "Audio Module Class".into(),
            sub_categories: " Instrument|Synth ".into(),
            vendor: "Class Vendor".into(),
            version: " 1.2 ".into(),
            sdk_version: String::new(),
            class_flags: 0,
            cardinality: 0,
        };
        let factory = FactoryInfo {
            vendor: " Acme ".into(),
            ..FactoryInfo::default()
        };
        let entry = catalogue_entry(&class, &factory, "C:/x.vst3", (0, 2), (5, 9)).unwrap();
        assert_eq!(
            (entry.name.as_str(), entry.display_name.as_str()),
            ("Big Synth", "Big Synth")
        );
        assert_eq!(entry.vendor, "Acme");
        assert_eq!(entry.category, "Instrument|Synth");
        assert!(entry.instrument);
        assert_eq!(entry.version, "1.2");
        assert_eq!(entry.class_uid, class.class_uid());
        assert_eq!(entry.older_uid, class.older_uid());
        assert_eq!((entry.inputs, entry.outputs), (0, 2));
        assert_eq!((entry.file_time_ms, entry.scanned_ms), (5, 9));
        assert_eq!(entry.format, "VST3");

        let old = Vst3ClassInfo {
            sub_categories: String::new(),
            ..class
        };
        let entry =
            catalogue_entry(&old, &FactoryInfo::default(), "C:/x.vst3", (2, 2), (0, 0)).unwrap();
        assert_eq!(entry.category, "Audio Module Class", "version-1 factory");
        assert_eq!(entry.vendor, "Class Vendor", "class vendor stands in");
        assert!(!entry.instrument);
    }

    #[test]
    fn plugin_paths_and_search_paths() {
        let format = Vst3Format::new();
        assert!(format.is_plugin_path(Path::new("C:/x/Foo.VST3")));
        assert!(!format.is_plugin_path(Path::new("C:/x/Foo.dll")));
        assert!(
            !format.default_search_paths().is_empty()
                || cfg!(not(any(
                    target_os = "windows",
                    target_os = "macos",
                    target_os = "linux"
                )))
        );
    }

    #[test]
    fn module_info_names_the_class_of_a_legacy_entry_without_loading() {
        let cid: [u8; 16] = *b"VSEXfsPserum 2\0\0";
        let hex: String = cid.iter().map(|b| format!("{b:02X}")).collect();
        let mut com = cid;
        com[..4].reverse();
        com.swap(4, 5);
        com.swap(6, 7);
        let com_hex: String = com.iter().map(|b| format!("{b:02X}")).collect();
        let info = |written: &str| {
            format!(
                r#"{{"Classes": [
                    {{"CID": "{written}", "Category": "Component Controller Class", "Name": "Serum"}},
                    {{"CID": "{written}", "Category": "Audio Module Class", "Name": "Serum "}}
                ]}}"#
            )
        };
        let entry = CatalogueEntry {
            name: "Serum".into(),
            class_uid: legacy::catalogue_entry::vst3_class_uid(&cid),
            older_uid: legacy::catalogue_entry::vst3_older_uid(&cid),
            ..CatalogueEntry::default()
        };
        // Either writer convention resolves to the class id in memory order.
        assert_eq!(
            class_id_in_module_info(&info(&hex), &entry),
            Some(hex.clone())
        );
        assert_eq!(
            class_id_in_module_info(&info(&com_hex), &entry),
            Some(hex.clone())
        );
        // Only the deprecated id matches: still the class.
        let deprecated = CatalogueEntry {
            class_uid: 7,
            ..entry.clone()
        };
        assert_eq!(
            class_id_in_module_info(&info(&hex), &deprecated),
            Some(hex.clone())
        );
        // Another name or other ids: no class.
        let other = CatalogueEntry {
            name: "Other".into(),
            ..entry.clone()
        };
        assert_eq!(class_id_in_module_info(&info(&hex), &other), None);
        let wrong = CatalogueEntry {
            class_uid: 1,
            older_uid: 2,
            ..entry.clone()
        };
        assert_eq!(class_id_in_module_info(&info(&hex), &wrong), None);
        assert_eq!(class_id_in_module_info("not json", &entry), None);
        // A bundle without module info: nothing to read, nothing loaded.
        let missing = CatalogueEntry {
            location: "Z:/definitely/not/here.vst3".into(),
            ..entry
        };
        assert_eq!(Vst3Format::new().legacy_class_id_unloaded(&missing), None);
    }

    #[test]
    fn missing_module_is_a_load_error() {
        let format = Vst3Format::new();
        let err = format
            .scan(Path::new("Z:/definitely/not/here.vst3"))
            .unwrap_err();
        assert!(matches!(err, PluginError::LoadFailed(_)));
    }
}
