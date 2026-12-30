//! `PluginDatabase\needs_all_output_buses.txt` of the legacy host: the
//! instruments whose output buses must all stay enabled.
//!
//! One `Manufacturer|Name` key per line (both trimmed); blank lines are ignored. The list always
//! holds [`BUILT_IN`], whose auxiliary outputs must stay on. It learns: an
//! instrument that faults while processing with an output bus disabled is added, so its next
//! load enables every output bus ([`crate::InstantiateConfig::all_output_buses`]). Only the main
//! output bus is heard in a slot; multi-output channels read the others.
//!
//! Control and main threads only.

use std::io;
use std::path::{Path, PathBuf};

use super::known_plugins::atomic_replace_text;
use crate::{PluginCategory, PluginController, PluginDescriptor};

/// File name inside `PluginDatabase`.
pub const FILE_NAME: &str = "needs_all_output_buses.txt";

/// Key always in the list.
pub const BUILT_IN: &str = "Spectrasonics|Trilian";

/// The legacy key of a plugin: `manufacturer|name`, both trimmed.
pub fn key(vendor: &str, name: &str) -> String {
    format!("{}|{}", vendor.trim(), name.trim())
}

/// The instruments that get every output bus enabled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputBusList {
    path: Option<PathBuf>,
    keys: Vec<String>,
}

impl Default for OutputBusList {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl OutputBusList {
    /// The built-in list, not backed by a file.
    pub fn in_memory() -> Self {
        Self {
            path: None,
            keys: vec![BUILT_IN.to_owned()],
        }
    }

    /// Reads `path` (a missing or unreadable file gives the built-in list). Additions are written
    /// back to it.
    pub fn load(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let mut list = Self::in_memory();
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines() {
                list.insert(line.trim());
            }
        }
        list.path = Some(path);
        list
    }

    /// The list file, if any.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Keys in list order.
    pub fn keys(&self) -> &[String] {
        &self.keys
    }

    fn insert(&mut self, key: &str) -> bool {
        if key.is_empty() || self.keys.iter().any(|k| k == key) {
            return false;
        }
        self.keys.push(key.to_owned());
        true
    }

    /// `true` when `descriptor` is listed.
    pub fn contains(&self, descriptor: &PluginDescriptor) -> bool {
        let key = key(&descriptor.vendor, &descriptor.name);
        self.keys.contains(&key)
    }

    /// `true` when `descriptor` should load with every output bus enabled: a listed instrument.
    pub fn wants_all_outputs(&self, descriptor: &PluginDescriptor) -> bool {
        descriptor.category == PluginCategory::Instrument && self.contains(descriptor)
    }

    /// Adds `descriptor` and rewrites the file (one key per line, trailing newline). Returns
    /// `false` when it was already listed. On a write error the key stays in memory.
    pub fn add(&mut self, descriptor: &PluginDescriptor) -> io::Result<bool> {
        if !self.insert(&key(&descriptor.vendor, &descriptor.name)) {
            return Ok(false);
        }
        if let Some(path) = &self.path {
            let mut text = self.keys.join("\n");
            text.push('\n');
            atomic_replace_text(path, &text, false)?;
        }
        Ok(true)
    }

    /// Legacy learning after a processing fault: an instrument whose negotiation left output
    /// buses disabled is added. Returns whether it was added.
    pub fn learn_from_fault(
        &mut self,
        descriptor: &PluginDescriptor,
        controller: &dyn PluginController,
    ) -> io::Result<bool> {
        if descriptor.category != PluginCategory::Instrument
            || controller.disabled_output_buses() == 0
        {
            return Ok(false);
        }
        self.add(descriptor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PluginFormatKind;
    use hyperion_core::BusLayout;

    fn descriptor(vendor: &str, name: &str, category: PluginCategory) -> PluginDescriptor {
        PluginDescriptor {
            format: PluginFormatKind::Vst3,
            id: "x".into(),
            name: name.into(),
            vendor: vendor.into(),
            version: String::new(),
            category,
            sub_categories: Vec::new(),
            path: PathBuf::new(),
            layout: BusLayout::default(),
            has_editor: false,
            sdk_version: String::new(),
        }
    }

    #[test]
    fn built_in_key_and_trimming() {
        let list = OutputBusList::in_memory();
        assert_eq!(list.keys(), [BUILT_IN]);
        let trilian = descriptor(" Spectrasonics ", "Trilian ", PluginCategory::Instrument);
        assert!(list.wants_all_outputs(&trilian));
        let effect = descriptor("Spectrasonics", "Trilian", PluginCategory::Effect);
        assert!(list.contains(&effect));
        assert!(!list.wants_all_outputs(&effect), "instruments only");
        assert!(!list.contains(&descriptor(
            "spectrasonics",
            "Trilian",
            PluginCategory::Instrument
        )));
    }

    #[test]
    fn file_round_trip_and_additions() {
        let dir = std::env::temp_dir().join(format!("hyp-outbus-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE_NAME);
        std::fs::write(
            &path,
            "\n  Acme|Synth  \r\nAcme|Synth\nSpectrasonics|Trilian\n",
        )
        .unwrap();
        let mut list = OutputBusList::load(&path);
        assert_eq!(list.keys(), [BUILT_IN, "Acme|Synth"]);

        let keys = descriptor("Vendor", "Keys", PluginCategory::Instrument);
        assert!(list.add(&keys).unwrap());
        assert!(!list.add(&keys).unwrap());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "Spectrasonics|Trilian\nAcme|Synth\nVendor|Keys\n"
        );
        assert!(OutputBusList::load(&path).contains(&keys));

        let missing = OutputBusList::load(dir.join("none.txt"));
        assert_eq!(missing.keys(), [BUILT_IN]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
