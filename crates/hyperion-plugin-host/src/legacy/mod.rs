//! Byte-exact compatibility with the plugin data written by HyperION 1.x.
//!
//! The encodings themselves (the 1.x base64 text, the `VC2!` binary-XML container, the
//! 1.x XML text layout and the 1.x string hash) come from `hyperion-compat`. Plugin-specific
//! layouts built on top of them (the VST3 and CLAP state containers, catalogue `PLUGIN` entries,
//! identifier strings) live here, together with the plugin catalogue file
//! (`plugin_database.xml`) and the output-bus quirk list (`needs_all_output_buses.txt`).

pub mod catalogue_entry;
pub mod clap_preset_cache;
pub mod clap_state;
pub mod custom_folders;
pub mod known_plugins;
pub mod output_buses;
pub mod plugin_preset;
pub mod preset_library;
pub mod programs;
pub mod slow_editors;
pub mod vst3_preset;
pub mod vst3_state;

pub use catalogue_entry::{CatalogueEntry, format_kind, format_name};
pub use clap_preset_cache::ClapPresetCache;
pub use clap_state::ClapParamSnapshot;
pub use hyperion_compat::xml::{XmlChild, XmlError, XmlStyle, XmlTag};
pub use known_plugins::{PluginCatalogue, PluginDatabaseStore};
pub use output_buses::OutputBusList;
pub use plugin_preset::{HostControls, LoadedPreset, PluginPreset};
pub use slow_editors::SlowEditorList;
pub use vst3_state::Vst3StateBlob;

/// Lower-case hexadecimal of the 32-bit two's-complement pattern of `value`, without padding,
/// as 1.x wrote ids in its files.
pub fn hex32(value: i32) -> String {
    hyperion_compat::numtext::hex32(value)
}

/// Lower-case hexadecimal of the 64-bit two's-complement pattern of `value`, without padding.
pub fn hex64(value: i64) -> String {
    hyperion_compat::numtext::hex64(value)
}

/// Milliseconds since the Unix epoch (negative before it).
pub(crate) fn millis_since_epoch(time: std::time::SystemTime) -> i64 {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_millis()).unwrap_or(i64::MAX),
        Err(before) => i64::try_from(before.duration().as_millis()).map_or(i64::MIN, |ms| -ms),
    }
}

/// Modification time of `path` in ms since the epoch (0 when unavailable).
pub(crate) fn modified_ms(path: &std::path::Path) -> i64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map_or(0, millis_since_epoch)
}
