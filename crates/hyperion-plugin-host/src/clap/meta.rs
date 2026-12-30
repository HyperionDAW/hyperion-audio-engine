//! CLAP metadata rules shared by the scanner and the format adapter, following the legacy host:
//! module paths, default search folders, the 1.x catalogue category built from CLAP
//! features and the 32-bit id derived from the CLAP plugin id.

use std::path::{Path, PathBuf};

use hyperion_compat::hash32_1x;

use crate::PluginCategory;

/// Legacy format name.
pub const FORMAT_NAME: &str = "CLAP";

/// The legacy `uniqueId` (and `uid`) of a CLAP plugin: the 1.x 32-bit string hash of its
/// CLAP id, which tells plugins of one module apart.
pub fn unique_id(clap_id: &str) -> i32 {
    hash32_1x(clap_id)
}

/// `true` for a `.clap` module path: a file on Windows and Linux, a bundle directory on macOS.
pub fn is_clap_path(path: &Path) -> bool {
    let has_extension = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("clap"));
    if !has_extension {
        return false;
    }
    if cfg!(target_os = "macos") {
        path.is_dir()
    } else {
        path.is_file()
    }
}

/// Folders from the CLAP specification plus the absolute entries of `CLAP_PATH`.
pub fn default_search_paths() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut add = |p: PathBuf| {
        if !paths.contains(&p) {
            paths.push(p);
        }
    };
    let env = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    if cfg!(target_os = "windows") {
        let mut any_common = false;
        for variable in ["COMMONPROGRAMFILES", "CommonProgramW6432"] {
            if let Some(common) = env(variable) {
                add(PathBuf::from(common).join("CLAP"));
                any_common = true;
            }
        }
        if !any_common {
            add(PathBuf::from(r"C:\Program Files\Common Files\CLAP"));
        }
        if let Some(local) = env("LOCALAPPDATA") {
            add(PathBuf::from(local)
                .join("Programs")
                .join("Common")
                .join("CLAP"));
        }
    } else if cfg!(target_os = "macos") {
        add(PathBuf::from("/Library/Audio/Plug-Ins/CLAP"));
        if let Some(home) = env("HOME") {
            add(PathBuf::from(home).join("Library/Audio/Plug-Ins/CLAP"));
        }
    } else {
        if let Some(home) = env("HOME") {
            add(PathBuf::from(home).join(".clap"));
        }
        add(PathBuf::from("/usr/lib/clap"));
    }
    if let Some(list) = env("CLAP_PATH") {
        for entry in std::env::split_paths(&list) {
            let text = entry.to_string_lossy();
            let trimmed = text.trim().trim_matches('"');
            let entry = PathBuf::from(trimmed);
            if !trimmed.is_empty() && entry.is_absolute() {
                add(entry);
            }
        }
    }
    paths
}

const INSTRUMENT_CATEGORIES: &[(&str, &str)] = &[
    ("drum-machine", "Drum"),
    ("drum", "Drum"),
    ("sampler", "Sampler"),
    ("synthesizer", "Synth"),
];

const EFFECT_CATEGORIES: &[(&str, &str)] = &[
    ("reverb", "Reverb"),
    ("delay", "Delay"),
    ("equalizer", "EQ"),
    ("compressor", "Dynamics"),
    ("limiter", "Dynamics"),
    ("expander", "Dynamics"),
    ("gate", "Dynamics"),
    ("transient-shaper", "Dynamics"),
    ("distortion", "Distortion"),
    ("filter", "Filter"),
    ("chorus", "Modulation"),
    ("flanger", "Modulation"),
    ("phaser", "Modulation"),
    ("tremolo", "Modulation"),
    ("pitch-correction", "Pitch Shift"),
    ("pitch-shifter", "Pitch Shift"),
    ("analyzer", "Analyzer"),
    ("restoration", "Restoration"),
    ("mastering", "Mastering"),
    ("utility", "Tools"),
];

/// `true` when `features` lists the `instrument` feature.
pub fn is_instrument(features: &[String]) -> bool {
    features.iter().any(|f| f == "instrument")
}

/// The legacy VST3-style category text (`"Instrument|Synth"`, `"Fx|Reverb"`, `"Fx"`, ...): the
/// first matching entry of the legacy tables, in table order.
pub fn legacy_category(features: &[String]) -> String {
    let has = |feature: &str| features.iter().any(|f| f == feature);
    if is_instrument(features) {
        return INSTRUMENT_CATEGORIES
            .iter()
            .find(|(feature, _)| has(feature))
            .map_or_else(
                || "Instrument".to_owned(),
                |(_, c)| format!("Instrument|{c}"),
            );
    }
    let sub = EFFECT_CATEGORIES
        .iter()
        .find(|(feature, _)| has(feature))
        .map(|(_, c)| *c)
        .or_else(|| has("note-effect").then_some("Note Effect"));
    sub.map_or_else(|| "Fx".to_owned(), |c| format!("Fx|{c}"))
}

/// Coarse category for a [`crate::PluginDescriptor`].
pub fn category(features: &[String]) -> PluginCategory {
    let has = |feature: &str| features.iter().any(|f| f == feature);
    if is_instrument(features) {
        PluginCategory::Instrument
    } else if has("analyzer") {
        PluginCategory::Analyzer
    } else if has("note-effect") && !has("audio-effect") {
        PluginCategory::NoteEffect
    } else if has("audio-effect") || !features.is_empty() {
        PluginCategory::Effect
    } else {
        PluginCategory::Other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn features(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn legacy_categories() {
        assert_eq!(
            legacy_category(&features(&["instrument", "synthesizer", "stereo"])),
            "Instrument|Synth"
        );
        assert_eq!(
            legacy_category(&features(&["instrument", "sampler", "drum"])),
            "Instrument|Drum",
            "table order wins"
        );
        assert_eq!(legacy_category(&features(&["instrument"])), "Instrument");
        assert_eq!(
            legacy_category(&features(&["audio-effect", "delay", "reverb"])),
            "Fx|Reverb"
        );
        assert_eq!(
            legacy_category(&features(&["audio-effect", "limiter"])),
            "Fx|Dynamics"
        );
        assert_eq!(
            legacy_category(&features(&["note-effect"])),
            "Fx|Note Effect"
        );
        assert_eq!(legacy_category(&features(&["audio-effect"])), "Fx");
        assert_eq!(legacy_category(&[]), "Fx");
    }

    #[test]
    fn coarse_categories() {
        assert_eq!(
            category(&features(&["instrument"])),
            PluginCategory::Instrument
        );
        assert_eq!(
            category(&features(&["audio-effect", "analyzer"])),
            PluginCategory::Analyzer
        );
        assert_eq!(
            category(&features(&["note-effect"])),
            PluginCategory::NoteEffect
        );
        assert_eq!(
            category(&features(&["audio-effect"])),
            PluginCategory::Effect
        );
        assert_eq!(category(&[]), PluginCategory::Other);
    }

    #[test]
    fn ids_and_paths() {
        assert_eq!(unique_id("a"), 97);
        assert_eq!(
            unique_id("org.hyperion.gain"),
            hash32_1x("org.hyperion.gain")
        );
        assert!(!is_clap_path(Path::new("missing.clap")));
        assert!(!is_clap_path(Path::new("plugin.vst3")));
        assert!(!default_search_paths().is_empty());
    }
}
