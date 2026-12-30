//! [`ClapFormat`]: module loading, plugin enumeration, legacy catalogue entries and
//! instantiation.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use clack_host::prelude::PluginEntry;
use hyperion_core::BusLayout;

use super::controller::ClapController;
use super::editor::supports_embedding;
use super::instance::ClapCore;
use super::meta;
use super::processor::ClapProcessor;
use crate::legacy::{self, CatalogueEntry, ClapPresetCache};
use crate::reported::MAX_CLASSES;
use crate::shield;
use crate::{
    InstantiateConfig, PluginDescriptor, PluginError, PluginFormat, PluginFormatKind,
    PluginInstance,
};

/// Messages queued between the halves.
const PARAM_QUEUE_CAPACITY: usize = 4096;

/// What a module's factory says about one plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClapPluginInfo {
    /// CLAP plugin id (`com.vendor.plugin`).
    pub id: String,
    /// Name.
    pub name: String,
    /// Vendor.
    pub vendor: String,
    /// Version text.
    pub version: String,
    /// Description.
    pub description: String,
    /// Feature strings (`instrument`, `audio-effect`, ...).
    pub features: Vec<String>,
}

/// The CLAP plugin format.
#[derive(Debug, Default, Clone, Copy)]
pub struct ClapFormat {
    _private: (),
}

fn lossy(text: Option<&core::ffi::CStr>) -> String {
    text.map(|t| t.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Same number of buses with the same channel counts.
fn same_channels(a: &BusLayout, b: &BusLayout) -> bool {
    let counts = |l: &BusLayout| -> (Vec<usize>, Vec<usize>) {
        (
            l.inputs.iter().map(|b| b.layout.channel_count()).collect(),
            l.outputs.iter().map(|b| b.layout.channel_count()).collect(),
        )
    };
    counts(a) == counts(b)
}

impl ClapFormat {
    /// The format.
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads the module at `path` (entry `init` runs inside the crash shield).
    pub fn entry(&self, path: &Path) -> Result<PluginEntry, PluginError> {
        let _inside = crate::crash_marker::inside(PluginFormatKind::Clap, path, "");
        if !path.exists() {
            return Err(PluginError::LoadFailed(format!(
                "{}: no such module",
                path.display()
            )));
        }
        // SAFETY: loading a plugin module runs its code; callers only load modules the user chose
        // (or our own fixtures), and faults in the entry point are contained.
        match shield::call(|| unsafe { PluginEntry::load(path) }) {
            Ok(Ok(entry)) => Ok(entry),
            Ok(Err(e)) => Err(PluginError::LoadFailed(format!("{}: {e}", path.display()))),
            Err(fault) => Err(PluginError::Crashed(format!("{}: {fault}", path.display()))),
        }
    }

    /// The ARA factories the module lists (`org.ara-audio.ara.factory/2`), in module order;
    /// empty when it has none. Reading runs plug-in code inside the crash shield.
    pub fn ara_factories(&self, path: &Path) -> Result<Vec<super::ClapAraFactory>, PluginError> {
        let entry = self.entry(path)?;
        let _inside = crate::crash_marker::inside(PluginFormatKind::Clap, path, "");
        shield::call(|| super::ara::read_factories(&entry))
            .map_err(|fault| PluginError::Crashed(format!("{}: {fault}", path.display())))
    }

    /// Creates an ARA document controller called `name` from the ARA factory of `plugin_id`
    /// (the module's first ARA factory when `None`); `None` when the module lists none. The
    /// document keeps the module loaded.
    pub fn ara_document(
        &self,
        path: &Path,
        plugin_id: Option<&str>,
        name: &str,
    ) -> Result<Option<crate::ara::AraDocument>, PluginError> {
        let entry = self.entry(path)?;
        let _inside = crate::crash_marker::inside(PluginFormatKind::Clap, path, "");
        let record = shield::call(|| super::ara::factory_record(&entry, plugin_id))
            .map_err(|fault| PluginError::Crashed(format!("{}: {fault}", path.display())))?;
        let Some(record) = record else {
            return Ok(None);
        };
        // SAFETY: the record lives until the entry's `deinit`; the document keeps the entry.
        unsafe { crate::ara::AraDocument::create(record, std::sync::Arc::new(entry), name) }
            .map(Some)
            .map_err(|e| PluginError::LoadFailed(format!("{}: {e}", path.display())))
    }

    /// Plugins listed by the module's factory, in factory order.
    pub fn plugins(&self, path: &Path) -> Result<Vec<ClapPluginInfo>, PluginError> {
        Self::list(&self.entry(path)?, path)
    }

    /// Reads from the loaded module inside the crash shield. An ordinary scan worker ends on a
    /// fault, so the scanner sees the crash; elsewhere the faulted module stays loaded and is
    /// not called again for this read (not even `deinit`).
    fn read<R>(entry: &PluginEntry, path: &Path, f: impl FnMut() -> R) -> Result<R, PluginError> {
        shield::call(f).map_err(|fault| {
            crate::scan::end_worker_on_fault(&fault);
            core::mem::forget(entry.clone());
            PluginError::Crashed(format!("{}: {fault}", path.display()))
        })
    }

    fn list(entry: &PluginEntry, path: &Path) -> Result<Vec<ClapPluginInfo>, PluginError> {
        Self::read(entry, path, || Self::list_unshielded(entry))
    }

    fn list_unshielded(entry: &PluginEntry) -> Vec<ClapPluginInfo> {
        let Some(factory) = entry.get_plugin_factory() else {
            return Vec::new();
        };
        factory
            .plugin_descriptors()
            .take(usize::try_from(MAX_CLASSES).unwrap_or(usize::MAX))
            .filter_map(|d| {
                let id = lossy(d.id());
                (!id.is_empty()).then(|| ClapPluginInfo {
                    id,
                    name: lossy(d.name()),
                    vendor: lossy(d.vendor()),
                    version: lossy(d.version()),
                    description: lossy(d.description()),
                    features: d
                        .features()
                        .map(|f| f.to_string_lossy().into_owned())
                        .collect(),
                })
            })
            .collect()
    }

    fn sdk_version(entry: &PluginEntry, path: &Path) -> Result<String, PluginError> {
        Self::read(entry, path, || {
            let v = entry.version();
            format!("CLAP {}.{}.{}", v.major, v.minor, v.revision)
        })
    }

    /// `true` when the plugin can embed its editor (main thread).
    fn has_editor(core: &ClapCore) -> bool {
        core.ext.gui.is_some_and(|gui| {
            core.main(|i| supports_embedding(&gui, &i.plugin_handle()))
                .unwrap_or(false)
        })
    }

    fn descriptor(
        info: &ClapPluginInfo,
        path: &Path,
        core: &ClapCore,
        sdk_version: String,
    ) -> PluginDescriptor {
        PluginDescriptor {
            format: PluginFormatKind::Clap,
            id: info.id.clone(),
            name: info.name.trim().to_owned(),
            vendor: info.vendor.trim().to_owned(),
            version: info.version.trim().to_owned(),
            category: meta::category(&info.features),
            sub_categories: meta::legacy_category(&info.features)
                .split('|')
                .map(str::to_owned)
                .collect(),
            path: path.to_path_buf(),
            layout: core.ports.layout(),
            has_editor: Self::has_editor(core),
            sdk_version,
        }
    }

    /// Catalogue entries for the module at `path`, as the legacy scanner produced them: one per
    /// factory plugin that initializes (created and initialized, never activated, to read its
    /// ports), name and version trimmed, descriptive name from the description, category from
    /// the features, channel counts of the first input and output port, `uniqueId` =
    /// `uid` = hash of the CLAP id, shared container when the module holds several
    /// plugins. Runs in the scanner process.
    pub fn catalogue_entries(&self, path: &Path) -> Result<Vec<CatalogueEntry>, PluginError> {
        let entry = self.entry(path)?;
        let infos = Self::list(&entry, path)?;
        let shared = infos.len() > 1;
        let file = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let file_time = legacy::modified_ms(path);
        let now = legacy::millis_since_epoch(std::time::SystemTime::now());
        // Why a plug-in could not be made: reported when that leaves no type at all.
        let mut refused: Option<String> = None;
        let mut out = Vec::new();
        for info in &infos {
            let core = match ClapCore::create(entry.clone(), path, &info.id) {
                Ok(core) => core,
                Err(error) => {
                    refused.get_or_insert_with(|| {
                        format!("{} could not be created: {error}", info.name.trim())
                    });
                    continue;
                }
            };
            let channels = |ports: &[super::instance::Port]| {
                ports
                    .first()
                    .map_or(0, |p| i32::try_from(p.channels).unwrap_or(64))
            };
            let num_inputs = channels(&core.ports.inputs);
            let num_outputs = channels(&core.ports.outputs);
            drop(core);
            let name = info.name.trim().to_owned();
            let description = info.description.trim();
            let id = meta::unique_id(&info.id);
            out.push(CatalogueEntry {
                display_name: if description.is_empty() {
                    name.clone()
                } else {
                    description.to_owned()
                },
                name,
                format: meta::FORMAT_NAME.to_owned(),
                category: meta::legacy_category(&info.features),
                vendor: info.vendor.trim().to_owned(),
                version: info.version.trim().to_owned(),
                location: file.to_string_lossy().into_owned(),
                class_uid: id,
                instrument: meta::is_instrument(&info.features),
                file_time_ms: file_time,
                scanned_ms: now,
                inputs: num_inputs,
                outputs: num_outputs,
                shell: shared,
                // ARA 2: the plug-in's own feature list says whether it offers ARA.
                ara: crate::ara::clap_ara_feature(&info.features).is_some(),
                older_uid: id,
            });
        }
        if let (true, Some(refused)) = (out.is_empty(), refused) {
            return Err(PluginError::LoadFailed(refused));
        }
        Ok(out)
    }

    /// Resolves a catalogue or project entry to its plugin with the legacy rule: the plugin whose
    /// id hash equals the entry's `uniqueId` or `uid`, otherwise the first whose trimmed
    /// name equals the entry name.
    pub fn descriptor_for_legacy(
        &self,
        entry: &CatalogueEntry,
    ) -> Result<PluginDescriptor, PluginError> {
        let path = Path::new(&entry.location);
        let module = self.entry(path)?;
        let info = Self::legacy_info(&module, path, entry)?;
        let sdk = Self::sdk_version(&module, path)?;
        let core = ClapCore::create(module, path, &info.id)?;
        Ok(Self::descriptor(&info, path, &core, sdk))
    }

    /// [`descriptor_for_legacy`](Self::descriptor_for_legacy) without creating the plugin: the
    /// module's factory description only, with an empty layout and no editor. Enough to
    /// [`instantiate`](PluginFormat::instantiate), which reads the layout and the editor from the
    /// instance it creates (main thread; loads the module).
    pub fn unopened_descriptor_for_legacy(
        &self,
        entry: &CatalogueEntry,
    ) -> Result<PluginDescriptor, PluginError> {
        let path = Path::new(&entry.location);
        let module = self.entry(path)?;
        let info = Self::legacy_info(&module, path, entry)?;
        Ok(PluginDescriptor {
            format: PluginFormatKind::Clap,
            id: info.id.clone(),
            name: info.name.trim().to_owned(),
            vendor: info.vendor.trim().to_owned(),
            version: info.version.trim().to_owned(),
            category: meta::category(&info.features),
            sub_categories: meta::legacy_category(&info.features)
                .split('|')
                .map(str::to_owned)
                .collect(),
            path: path.to_path_buf(),
            layout: BusLayout::default(),
            has_editor: false,
            sdk_version: Self::sdk_version(&module, path)?,
        })
    }

    /// The factory plugin a legacy entry names: `uniqueId` or `uid` (hash of the CLAP
    /// id), else the trimmed name.
    fn legacy_info(
        module: &PluginEntry,
        path: &Path,
        entry: &CatalogueEntry,
    ) -> Result<ClapPluginInfo, PluginError> {
        let infos = Self::list(module, path)?;
        infos
            .iter()
            .find(|i| {
                let id = meta::unique_id(&i.id);
                id == entry.class_uid || id == entry.older_uid
            })
            .or_else(|| infos.iter().find(|i| i.name.trim() == entry.name))
            .cloned()
            .ok_or_else(|| PluginError::NotFound(entry.slot_identifier()))
    }
}

/// The ARA binding step of an instantiation: the created, initialized instance core.
type BindFn<'a> = dyn FnMut(&Arc<ClapCore>) -> Result<(), PluginError> + 'a;

impl PluginFormat for ClapFormat {
    fn kind(&self) -> PluginFormatKind {
        PluginFormatKind::Clap
    }

    fn default_search_paths(&self) -> Vec<PathBuf> {
        meta::default_search_paths()
    }

    fn is_plugin_path(&self, path: &Path) -> bool {
        meta::is_clap_path(path)
    }

    fn scan(&self, path: &Path) -> Result<Vec<PluginDescriptor>, PluginError> {
        let entry = self.entry(path)?;
        let sdk = Self::sdk_version(&entry, path)?;
        let mut out = Vec::new();
        for info in Self::list(&entry, path)? {
            let core = ClapCore::create(entry.clone(), path, &info.id)?;
            out.push(Self::descriptor(&info, path, &core, sdk.clone()));
        }
        Ok(out)
    }

    fn instantiate(
        &self,
        descriptor: &PluginDescriptor,
        config: &InstantiateConfig,
    ) -> Result<PluginInstance, PluginError> {
        self.instantiate_with_preset_cache(
            descriptor,
            config,
            super::preset_cache_folder().as_deref(),
        )
    }
}

impl ClapFormat {
    /// `PluginFormat::instantiate` with the preset cache folder given explicitly instead of
    /// taken from [`super::set_preset_cache_folder`] (`None`: discover without remembering).
    pub fn instantiate_with_preset_cache(
        &self,
        descriptor: &PluginDescriptor,
        config: &InstantiateConfig,
        preset_cache: Option<&Path>,
    ) -> Result<PluginInstance, PluginError> {
        self.instantiate_inner(descriptor, config, preset_cache, None)
    }

    /// [`PluginFormat::instantiate`] for an ARA plug-in bound to `document` with `roles`: the
    /// plug-in is bound through its ARA plug-in extension right after it is created and
    /// initialized, before it is activated (`ARACLAP.h`). The document must come from the same
    /// module ([`Self::ara_document`]) and holds the plug-in until it unbinds it or drops; while
    /// the plug-in is activated its playback renderer does not change. When the instance cannot
    /// be completed the binding is undone. Main thread.
    pub fn instantiate_ara(
        &self,
        descriptor: &PluginDescriptor,
        config: &InstantiateConfig,
        document: &mut crate::ara::AraDocument,
        roles: crate::ara::AraRoles,
    ) -> Result<(PluginInstance, crate::ara::AraBindingId), PluginError> {
        let mut bound = None;
        let mut bind = |core: &Arc<ClapCore>| -> Result<(), PluginError> {
            let plugin = core
                .main(|i| std::ptr::from_ref(i.raw_instance()))
                .ok_or_else(|| {
                    PluginError::Rejected("ARA binding: not on the plug-in's main thread".into())
                })?;
            let owner: Arc<dyn std::any::Any> = Arc::clone(core) as _;
            // SAFETY: `plugin` is the live, initialized instance `owner` keeps; this is its main
            // thread (checked by `main` above).
            let id =
                unsafe { document.bind_clap(plugin, roles, owner, Some(Arc::clone(&core.active))) }
                    .map_err(|e| PluginError::Rejected(format!("ARA binding: {e}")))?;
            bound = Some(id);
            Ok(())
        };
        let made = self.instantiate_inner(
            descriptor,
            config,
            super::preset_cache_folder().as_deref(),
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

    fn instantiate_inner(
        &self,
        descriptor: &PluginDescriptor,
        config: &InstantiateConfig,
        preset_cache: Option<&Path>,
        bind: Option<&mut BindFn<'_>>,
    ) -> Result<PluginInstance, PluginError> {
        let _inside =
            crate::crash_marker::inside(PluginFormatKind::Clap, &descriptor.path, &descriptor.name);
        let entry = self.entry(&descriptor.path)?;
        // A module may install its own fault handlers when it loads: chain them (POSIX).
        crate::shield::install();
        let mut core = ClapCore::create(entry, &descriptor.path, &descriptor.id)?;
        core.set_marker_name(&descriptor.name);
        let layout = core.ports.layout();
        if let Some(requested) = &config.layout
            && !same_channels(requested, &layout)
        {
            return Err(PluginError::Rejected(
                "CLAP audio ports are fixed: the requested layout does not match".into(),
            ));
        }
        let mut descriptor = descriptor.clone();
        descriptor.has_editor = Self::has_editor(&core);
        descriptor.layout = layout;

        // One channel pair per instance, shared by exactly these two halves: the controller tells
        // whether edits are in flight by comparing its sent count with the count the processor
        // publishes in `core.delivered`, so neither half may be paired with another queue.
        let (to_processor, from_controller) = hyperion_rt::spsc::channel(PARAM_QUEUE_CAPACITY);
        let (to_controller, from_processor) = hyperion_rt::spsc::channel(PARAM_QUEUE_CAPACITY);
        let core = Arc::new(core);
        if let Some(bind) = bind {
            bind(&core)?;
        }
        let controller =
            ClapController::new(Arc::clone(&core), descriptor, to_processor, from_processor)
                .with_preset_cache(preset_cache.map(ClapPresetCache::new));
        if core.is_poisoned() {
            return Err(PluginError::Crashed(
                core.fault()
                    .map_or_else(|| "plugin fault".to_owned(), |f| f.to_string()),
            ));
        }
        let processor = ClapProcessor::new(core, from_controller, to_controller);
        Ok(PluginInstance {
            processor: Box::new(processor),
            controller: Box::new(controller),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_missing_modules() {
        let format = ClapFormat::new();
        assert_eq!(format.kind(), PluginFormatKind::Clap);
        assert!(!format.is_plugin_path(Path::new("Z:/missing/plugin.clap")));
        assert!(!format.default_search_paths().is_empty());
        let err = format
            .scan(Path::new("Z:/definitely/not/here.clap"))
            .unwrap_err();
        assert!(matches!(err, PluginError::LoadFailed(_)));
    }

    #[test]
    fn layout_matching_counts_channels() {
        assert!(same_channels(
            &BusLayout::stereo_effect(),
            &BusLayout::stereo_effect()
        ));
        assert!(!same_channels(
            &BusLayout::stereo_effect(),
            &BusLayout::stereo_effect_with_sidechain()
        ));
    }
}
