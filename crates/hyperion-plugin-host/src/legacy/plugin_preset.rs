//! `.hyperionpluginpreset` files of the legacy host: a JSON object written
//! with the legacy JSON writer (multi line, `\r\n`, 2-space indent) in this property order:
//!
//! ```text
//! { "format": "HyperIONPluginPreset", "version": 1, "plugin": <identifier string>,
//!   "name": <plug-in name>, "state": <1.x base64 text of the plug-in state>,
//!   "hostControls": { "inputDb", "outputDb", "match", "compensationDb", "wet" } }
//! ```
//!
//! `hostControls` is optional (the slot's level trims and wet amount). The state is the same
//! opaque blob as in a project (`VC2!` for VST3, the CLAP state for CLAP).
//!
//! Loading follows the legacy rules: the file must be valid UTF-8 JSON with the right `format`,
//! `version == 1` and the plug-in's exact identifier string; the state must decode to at least
//! one byte; present host controls must be numbers in range (`match` a boolean). Older presets
//! that are not such a document are the raw state; they load only when the caller allows it
//! (the legacy "Import Legacy Preset" path). Control thread only.

use std::path::Path;

use hyperion_compat::json::{self, JsonLayout};
use hyperion_compat::{Datum, Object, base64};

use super::known_plugins::atomic_replace_text;
use crate::presets::PresetError;

/// File extension (without the dot).
pub const EXTENSION: &str = "hyperionpluginpreset";

/// The `format` value.
pub const FORMAT: &str = "HyperIONPluginPreset";

/// The only `version` written and accepted.
pub const VERSION: i32 = 1;

/// Range of the level trims, in dB.
pub const LEVEL_RANGE_DB: (f64, f64) = (-24.0, 24.0);

/// The slot's host controls stored with a preset.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HostControls {
    /// Input trim in dB.
    pub input_db: f32,
    /// Output trim in dB.
    pub output_db: f32,
    /// Level matching on.
    pub matched: bool,
    /// Level matching compensation in dB.
    pub compensation_db: f32,
    /// Wet amount, `0..=1`.
    pub wet: f32,
}

/// A HyperION plug-in preset.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginPreset {
    /// Legacy identifier string of the plug-in
    /// ([`super::CatalogueEntry::slot_identifier`]).
    pub plugin: String,
    /// Plug-in name.
    pub name: String,
    /// The plug-in state blob.
    pub state: Vec<u8>,
    /// Host controls, if stored.
    pub host_controls: Option<HostControls>,
}

/// What a preset file gave.
#[derive(Debug, Clone, PartialEq)]
pub enum LoadedPreset {
    /// A HyperION preset of the expected plug-in.
    Preset(PluginPreset),
    /// An older file without identity: the raw state (only with `allow_legacy`).
    Legacy(Vec<u8>),
}

impl LoadedPreset {
    /// The state blob.
    pub fn state(&self) -> &[u8] {
        match self {
            Self::Preset(p) => &p.state,
            Self::Legacy(state) => state,
        }
    }

    /// Host controls, if the preset has them.
    pub fn host_controls(&self) -> Option<HostControls> {
        match self {
            Self::Preset(p) => p.host_controls,
            Self::Legacy(_) => None,
        }
    }
}

impl PluginPreset {
    /// The file text, byte-exact with the legacy writer. Fails on an empty state (the legacy
    /// host refused to save one).
    ///
    /// # Errors
    /// [`PresetError::EmptyState`].
    pub fn encode(&self) -> Result<String, PresetError> {
        if self.state.is_empty() {
            return Err(PresetError::EmptyState);
        }
        let mut object = Object::new();
        object.set("format", FORMAT);
        object.set("version", VERSION);
        object.set("plugin", self.plugin.as_str());
        object.set("name", self.name.as_str());
        object.set("state", base64::encode(&self.state));
        if let Some(host) = &self.host_controls {
            let mut controls = Object::new();
            controls.set("inputDb", f64::from(host.input_db));
            controls.set("outputDb", f64::from(host.output_db));
            controls.set("match", host.matched);
            controls.set("compensationDb", f64::from(host.compensation_db));
            controls.set("wet", f64::from(host.wet));
            object.set("hostControls", controls);
        }
        Ok(json::to_string(
            &Datum::from(object),
            &JsonLayout::default(),
        ))
    }

    /// Parses a preset document and checks it belongs to `plugin` (identifier string).
    ///
    /// # Errors
    /// [`PresetError::NoIdentity`] when the bytes are not a HyperION preset document,
    /// [`PresetError::WrongPlugin`], [`PresetError::DamagedState`] and
    /// [`PresetError::InvalidHostControls`] as in the legacy host.
    pub fn decode(bytes: &[u8], plugin: &str) -> Result<Self, PresetError> {
        let document = std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| json::parse(text).ok())
            .unwrap_or_default();
        if document.member("format").to_text_1x() != FORMAT {
            return Err(PresetError::NoIdentity);
        }
        let identifier = document.member("plugin").to_text_1x();
        if document.member("version").to_i32() != VERSION || identifier != plugin {
            return Err(PresetError::WrongPlugin);
        }
        let state = base64::decode(&document.member("state").to_text_1x())
            .ok()
            .filter(|s| !s.is_empty())
            .ok_or(PresetError::DamagedState)?;
        let host_controls = if document.has_member("hostControls") {
            Some(host_controls(document.member("hostControls"))?)
        } else {
            None
        };
        Ok(Self {
            plugin: identifier,
            name: document.member("name").to_text_1x(),
            state,
            host_controls,
        })
    }

    /// Writes the preset atomically (the previous file is kept as `<name>.backup`, as in the
    /// legacy host).
    ///
    /// # Errors
    /// [`PresetError::EmptyState`] or [`PresetError::Io`].
    pub fn save(&self, path: &Path) -> Result<(), PresetError> {
        let text = self.encode()?;
        atomic_replace_text(path, &text, true).map_err(PresetError::Io)
    }
}

/// Validated host controls (legacy ranges).
#[allow(
    clippy::cast_possible_truncation,
    reason = "the legacy host stores floats; values are range-checked"
)]
fn host_controls(host: &Datum) -> Result<HostControls, PresetError> {
    let number = |name: &str, (low, high): (f64, f64)| {
        let value = host.member(name);
        let numeric = matches!(value, Datum::Int(_) | Datum::Long(_) | Datum::Double(_));
        let v = value.to_f64();
        (numeric && v.is_finite() && v >= low && v <= high)
            .then_some(v as f32)
            .ok_or(PresetError::InvalidHostControls)
    };
    if !host.is_object() {
        return Err(PresetError::InvalidHostControls);
    }
    let Datum::Bool(matched) = host.member("match") else {
        return Err(PresetError::InvalidHostControls);
    };
    Ok(HostControls {
        input_db: number("inputDb", LEVEL_RANGE_DB)?,
        output_db: number("outputDb", LEVEL_RANGE_DB)?,
        matched: *matched,
        compensation_db: number("compensationDb", LEVEL_RANGE_DB)?,
        wet: number("wet", (0.0, 1.0))?,
    })
}

/// Loads `path` for the plug-in with identifier string `plugin`. With `allow_legacy` a file
/// that is not a HyperION preset document is returned as the raw state.
///
/// # Errors
/// [`PresetError::Unreadable`] for a missing, unreadable or empty file, otherwise as
/// [`PluginPreset::decode`].
pub fn load(path: &Path, plugin: &str, allow_legacy: bool) -> Result<LoadedPreset, PresetError> {
    let bytes = std::fs::read(path)
        .ok()
        .filter(|b| !b.is_empty())
        .ok_or(PresetError::Unreadable)?;
    match PluginPreset::decode(&bytes, plugin) {
        Ok(preset) => Ok(LoadedPreset::Preset(preset)),
        Err(PresetError::NoIdentity) if allow_legacy => Ok(LoadedPreset::Legacy(bytes)),
        Err(e) => Err(e),
    }
}

/// The plug-in identifier stored in a preset file (`None` for anything else; files over
/// 64 MiB are not read), for listing presets by plug-in.
pub fn plugin_of(path: &Path) -> Option<String> {
    if std::fs::metadata(path).ok()?.len() > 64 * 1024 * 1024 {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let document = json::parse(&text).ok()?;
    (document.member("format").to_text_1x() == FORMAT)
        .then(|| document.member("plugin").to_text_1x())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "VST3-Gain-1a2b3c4d-5e6f7a8b";

    /// Hand-written in the legacy writer's layout (independent of `encode`): `\r\n`, 2 spaces,
    /// `"key": value`, the legacy base64 (`<size>.<digits>`).
    fn golden(host: bool) -> String {
        let state = base64::encode(b"VC2!state");
        let mut text = format!(
            "{{\r\n  \"format\": \"HyperIONPluginPreset\",\r\n  \"version\": 1,\r\n  \"plugin\": \"{ID}\",\r\n  \"name\": \"Gain\",\r\n  \"state\": \"{state}\""
        );
        if host {
            text.push_str(",\r\n  \"hostControls\": {\r\n    \"inputDb\": -3.5,\r\n    \"outputDb\": 1.25,\r\n    \"match\": true,\r\n    \"compensationDb\": 0.0,\r\n    \"wet\": 0.5\r\n  }");
        }
        text.push_str("\r\n}");
        text
    }

    #[test]
    fn legacy_text_round_trips_byte_exact() {
        for host in [false, true] {
            let text = golden(host);
            let preset = PluginPreset::decode(text.as_bytes(), ID).unwrap();
            assert_eq!(preset.state, b"VC2!state");
            assert_eq!(preset.name, "Gain");
            assert_eq!(preset.host_controls.is_some(), host);
            assert_eq!(preset.encode().unwrap(), text, "host controls {host}");
        }
        let preset = PluginPreset::decode(golden(true).as_bytes(), ID).unwrap();
        assert_eq!(
            preset.host_controls,
            Some(HostControls {
                input_db: -3.5,
                output_db: 1.25,
                matched: true,
                compensation_db: 0.0,
                wet: 0.5,
            })
        );
    }

    #[test]
    fn legacy_rejections() {
        let text = golden(false);
        assert!(matches!(
            PluginPreset::decode(text.as_bytes(), "VST3-Other-1-2"),
            Err(PresetError::WrongPlugin)
        ));
        let v2 = text.replace("\"version\": 1", "\"version\": 2");
        assert!(matches!(
            PluginPreset::decode(v2.as_bytes(), ID),
            Err(PresetError::WrongPlugin)
        ));
        let state = base64::encode(b"VC2!state");
        let empty = text.replace(&state, "0.");
        assert!(matches!(
            PluginPreset::decode(empty.as_bytes(), ID),
            Err(PresetError::DamagedState)
        ));
        for replacement in [
            "\"inputDb\": -30.0",
            "\"inputDb\": \"-3\"",
            "\"inputDb\": true",
        ] {
            let broken = golden(true).replace("\"inputDb\": -3.5", replacement);
            assert!(
                matches!(
                    PluginPreset::decode(broken.as_bytes(), ID),
                    Err(PresetError::InvalidHostControls)
                ),
                "{replacement}"
            );
        }
        let not_bool = golden(true).replace("\"match\": true", "\"match\": 1");
        assert!(matches!(
            PluginPreset::decode(not_bool.as_bytes(), ID),
            Err(PresetError::InvalidHostControls)
        ));
        assert!(matches!(
            PluginPreset::decode(b"\xff\xfe raw state", ID),
            Err(PresetError::NoIdentity)
        ));
        assert!(matches!(
            PluginPreset {
                plugin: ID.into(),
                name: "Gain".into(),
                state: Vec::new(),
                host_controls: None,
            }
            .encode(),
            Err(PresetError::EmptyState)
        ));
    }

    #[test]
    fn files_and_legacy_raw_state() {
        let dir = std::env::temp_dir().join(format!("hyp-preset-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("Gain.{EXTENSION}"));
        std::fs::write(&path, golden(true)).unwrap();
        let loaded = load(&path, ID, false).unwrap();
        assert_eq!(loaded.state(), b"VC2!state");
        assert!(loaded.host_controls().is_some());
        assert_eq!(plugin_of(&path).as_deref(), Some(ID));
        let LoadedPreset::Preset(preset) = loaded else {
            panic!("preset");
        };
        preset.save(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), golden(true));
        assert!(dir.join(format!("Gain.{EXTENSION}.backup")).is_file());

        let raw = dir.join(format!("Old.{EXTENSION}"));
        std::fs::write(&raw, b"\x01\x02raw").unwrap();
        assert!(matches!(
            load(&raw, ID, false),
            Err(PresetError::NoIdentity)
        ));
        assert_eq!(
            load(&raw, ID, true).unwrap(),
            LoadedPreset::Legacy(b"\x01\x02raw".to_vec())
        );
        assert_eq!(plugin_of(&raw), None);
        assert!(matches!(
            load(&dir.join("missing"), ID, true),
            Err(PresetError::Unreadable)
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
