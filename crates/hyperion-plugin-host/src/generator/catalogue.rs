//! Catalogue files of generator sounds (legacy layout).
//!
//! The catalogue lives in `<PluginDatabase>/GeneratorSounds` ([`folder`]): one file per scanned
//! instrument (`programs-<hex(64-bit 1.x string hash of the identifier string)>.xml`, [`discovery_file_name`]) and
//! one per saved sound (`saved-<id>.xml`). Drum previews are WAV files next to them. A file:
//!
//! ```text
//! <GENERATOR_SOUNDS version="1">
//!   <CATALOGUE_SOURCE><PLUGIN .../></CATALOGUE_SOURCE>      (optional: the scanned plug-in)
//!   <SOUND name role genre program note auditionChannel [auditionNotes] state [preview]>
//!     <PLUGIN .../>
//!   </SOUND>
//! </GENERATOR_SOUNDS>
//! ```
//!
//! `state` is the 1.x base64 text of the plug-in state (`"0."` when empty),
//! `auditionNotes` a comma list, `preview` a sibling file name. The worker's input file has the
//! same layout with one sound.
//!
//! The plug-in database folder is always passed in by the caller: this application's own
//! profile folder. The installed legacy application's catalogue is never written; [`read`] on its
//! files is only for read-only import.

use std::io;
use std::path::{Path, PathBuf};

use hyperion_compat::numtext::{hash64_1x, leading_i32};
use hyperion_compat::{XmlStyle, XmlTag, base64};

use super::{Role, Sound, classify, is_legal_file_name, program_trigger_note};
use crate::legacy::known_plugins::atomic_replace_text;
use crate::legacy::{CatalogueEntry, hex64};

/// Root element.
pub const ROOT_TAG: &str = "GENERATOR_SOUNDS";
/// The scanned plug-in of a discovery catalogue.
pub const SOURCE_TAG: &str = "CATALOGUE_SOURCE";
/// One sound.
pub const SOUND_TAG: &str = "SOUND";
/// Most audition notes kept per sound.
pub const MAX_AUDITION_NOTES: usize = 3;

/// The catalogue folder inside the plug-in database folder.
pub fn folder(plugin_database_folder: &Path) -> PathBuf {
    plugin_database_folder.join("GeneratorSounds")
}

/// File name of `plugin`'s discovery catalogue.
pub fn discovery_file_name(plugin: &CatalogueEntry) -> String {
    format!(
        "programs-{}.xml",
        hex64(hash64_1x(&plugin.slot_identifier()))
    )
}

/// Reads a catalogue file; a missing or unreadable file gives no sounds.
pub fn read(path: &Path) -> Vec<Sound> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    parse(&text, path.parent().unwrap_or(Path::new("")))
}

/// Parses catalogue text; previews resolve inside `directory`.
///
/// Like the legacy reader, an entry is dropped when its plug-in is not an instrument, its name is
/// empty, its role unknown or its state damaged, and when it has neither a program nor a state.
/// Older catalogues filed "808 Cowbell" and sub pads as 808; such names get their role again. A
/// program sound gets its trigger note ([`program_trigger_note`]); a preview rendered at another
/// note is dropped.
pub fn parse(text: &str, directory: &Path) -> Vec<Sound> {
    let Ok(root) = XmlTag::parse(text) else {
        return Vec::new();
    };
    if !root.is_named(ROOT_TAG) {
        return Vec::new();
    }
    root.tags()
        .filter_map(|entry| parse_sound(entry, directory))
        .collect()
}

pub(super) fn parse_sound(entry: &XmlTag, directory: &Path) -> Option<Sound> {
    let plugin = CatalogueEntry::from_xml(entry.first_tag("PLUGIN")?)?;
    if !plugin.instrument {
        return None;
    }
    let name = entry.attr_or_empty("name").to_owned();
    let stored = entry.attr_or_empty("role");
    let role = match classify(&name) {
        Some(corrected @ (Role::Lead | Role::Pad)) if stored == "808" => corrected,
        _ => Role::from_name(stored)?,
    };
    if name.is_empty() {
        return None;
    }
    let note = clamp_u8(entry.attr_int("note", 60), 0, 127);
    let audition_notes = entry
        .attr_or_empty("auditionNotes")
        .split(',')
        .filter(|t| !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()))
        .take(MAX_AUDITION_NOTES)
        .map(|t| clamp_u8(leading_i32(t), 0, 127))
        .collect();
    let state_text = entry.attr_or_empty("state");
    let state = if state_text.is_empty() {
        Vec::new()
    } else {
        base64::decode(state_text).ok()?
    };
    let preview_name = entry.attr_or_empty("preview");
    let preview = is_legal_file_name(preview_name).then(|| directory.join(preview_name));
    let mut sound = Sound {
        plugin,
        name,
        role,
        genre: entry.attr_or_empty("genre").to_owned(),
        program: entry.attr_int("program", -1),
        note,
        audition_channel: clamp_u8(entry.attr_int("auditionChannel", 1), 1, 16),
        state,
        preview,
        audition_notes,
    };
    if sound.program >= 0 && sound.state.is_empty() {
        // Older scans rendered every program at note 60: keep the sound, drop such a preview.
        let expected = program_trigger_note(&sound);
        if expected != sound.note {
            sound.preview = None;
        }
        sound.note = expected;
    }
    (sound.program >= 0 || !sound.state.is_empty()).then_some(sound)
}

fn clamp_u8(value: i32, low: u8, high: u8) -> u8 {
    u8::try_from(value.clamp(i32::from(low), i32::from(high))).unwrap_or(low)
}

/// The plug-in whose programs the catalogue at `path` lists; `None` for a saved sound. Older
/// catalogues have no source element: their file name and first sound tell it.
pub(super) fn scanned_plugin(path: &Path) -> Option<CatalogueEntry> {
    let root = XmlTag::parse(&std::fs::read_to_string(path).ok()?).ok()?;
    if !root.is_named(ROOT_TAG) {
        return None;
    }
    let plugin = |tag: &XmlTag| CatalogueEntry::from_xml(tag.first_tag("PLUGIN")?);
    if let Some(source) = root.first_tag(SOURCE_TAG) {
        return plugin(source);
    }
    let first = plugin(root.first_tag(SOUND_TAG)?)?;
    (path.file_name()? == std::ffi::OsStr::new(&discovery_file_name(&first))).then_some(first)
}

/// The catalogue element; `source` is the scanned plug-in of a discovery run. A preview is
/// written only while its file exists.
pub fn to_xml(sounds: &[Sound], source: Option<&CatalogueEntry>) -> XmlTag {
    let mut root = XmlTag::new(ROOT_TAG);
    root.put_int_attr("version", 1);
    if let Some(plugin) = source {
        root.push_tag(XmlTag::new(SOURCE_TAG))
            .push_tag(plugin.to_xml());
    }
    for sound in sounds {
        let entry = root.push_tag(XmlTag::new(SOUND_TAG));
        entry
            .put_attr("name", sound.name.as_str())
            .put_attr("role", sound.role.as_str())
            .put_attr("genre", sound.genre.as_str())
            .put_int_attr("program", i64::from(sound.program))
            .put_int_attr("note", i64::from(sound.note.min(127)))
            .put_int_attr(
                "auditionChannel",
                i64::from(sound.audition_channel.clamp(1, 16)),
            );
        if !sound.audition_notes.is_empty() {
            let notes: Vec<String> = sound
                .audition_notes
                .iter()
                .map(|n| n.min(&127).to_string())
                .collect();
            entry.put_attr("auditionNotes", notes.join(","));
        }
        entry.put_attr("state", base64::encode(&sound.state));
        if let Some(preview) = sound.preview.as_deref().filter(|p| p.is_file())
            && let Some(file_name) = preview.file_name()
        {
            entry.put_attr("preview", file_name.to_string_lossy().into_owned());
        }
        entry.push_tag(sound.plugin.to_xml());
    }
    root
}

/// Writes a catalogue file atomically (creating its folder).
///
/// # Errors
/// The file could not be written.
pub fn write(path: &Path, sounds: &[Sound], source: Option<&CatalogueEntry>) -> io::Result<()> {
    let text = to_xml(sounds, source).render(&XmlStyle::new());
    atomic_replace_text(path, &text, false)
}

/// Whether `path` is a catalogue of exactly this build of `plugin` (same identifier string,
/// version and file time), so discovery can skip it. Older non-empty catalogues have no source
/// element; their first sound names the plug-in.
pub fn matches_plugin(path: &Path, plugin: &CatalogueEntry) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(root) = XmlTag::parse(&text) else {
        return false;
    };
    if !root.is_named(ROOT_TAG) {
        return false;
    }
    let Some(source) = root
        .first_tag(SOURCE_TAG)
        .or_else(|| root.first_tag(SOUND_TAG))
    else {
        return false;
    };
    source
        .first_tag("PLUGIN")
        .and_then(CatalogueEntry::from_xml)
        .is_some_and(|previous| {
            previous.slot_identifier() == plugin.slot_identifier()
                && previous.version == plugin.version
                && previous.file_time_ms == plugin.file_time_ms
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synth() -> CatalogueEntry {
        CatalogueEntry {
            name: "Synth".to_owned(),
            display_name: "Synth".to_owned(),
            format: "VST3".to_owned(),
            category: "Instrument".to_owned(),
            vendor: "Vendor".to_owned(),
            version: "1.0".to_owned(),
            location: "C:\\Plugins\\Synth.vst3".to_owned(),
            class_uid: 0x1234,
            older_uid: 0x5678,
            instrument: true,
            file_time_ms: 1_700_000_000_000,
            outputs: 2,
            ..CatalogueEntry::default()
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("hyperion-generator-catalogue")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sounds_round_trip_through_the_file() {
        let dir = scratch("round_trip");
        let preview = dir.join("programs-1-0.wav");
        std::fs::write(&preview, b"RIFF").unwrap();
        let mut kick = Sound::new(synth(), "Kick Punchy", Role::Kick);
        kick.program = 0;
        kick.preview = Some(preview.clone());
        let mut saved = Sound::new(synth(), "My Pad", Role::Pad);
        saved.genre = "Ambient".to_owned();
        saved.state = vec![1, 2, 3, 250];
        saved.audition_channel = 3;
        saved.audition_notes = vec![40, 52];
        let path = dir.join("programs-1.xml");
        write(&path, &[kick.clone(), saved.clone()], Some(&synth())).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
        assert!(text.contains("state=\"0.\""), "empty state");
        assert!(text.contains("auditionNotes=\"40,52\""));
        let read_back = read(&path);
        assert_eq!(read_back, [kick, saved]);
        assert!(matches_plugin(&path, &synth()));
        let mut updated = synth();
        updated.version = "1.1".to_owned();
        assert!(!matches_plugin(&path, &updated));
        updated = synth();
        updated.file_time_ms += 1;
        assert!(!matches_plugin(&path, &updated));
    }

    /// As 1.x: nothing is kept in
    /// memory, so a catalogue saved again, added or removed reads as it is now, with no restart.
    #[test]
    fn a_catalogue_saved_again_added_or_removed_reads_fresh() {
        let dir = scratch("fresh");
        let path = dir.join("saved-1.xml");
        let mut snare = Sound::new(synth(), "Snare Sound", Role::Snare);
        snare.state = vec![9];
        write(&path, std::slice::from_ref(&snare), None).unwrap();
        assert_eq!(read(&path)[0].name, "Snare Sound");
        snare.name = "Updated Snare Sound".to_owned();
        write(&path, std::slice::from_ref(&snare), None).unwrap();
        assert_eq!(read(&path)[0].name, "Updated Snare Sound");
        let added = dir.join("added.xml");
        write(&added, std::slice::from_ref(&snare), None).unwrap();
        assert_eq!(read(&added).len(), 1);
        std::fs::remove_file(&added).unwrap();
        assert!(read(&added).is_empty(), "a removed catalogue has no sounds");
    }

    #[test]
    fn empty_discovery_catalogue_still_names_its_plugin() {
        let dir = scratch("empty");
        let path = dir.join(discovery_file_name(&synth()));
        assert!(
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("programs-")
        );
        write(&path, &[], Some(&synth())).unwrap();
        assert!(read(&path).is_empty());
        assert!(matches_plugin(&path, &synth()));
        assert!(!matches_plugin(&dir.join("missing.xml"), &synth()));
    }

    #[test]
    fn the_reader_applies_the_legacy_rules() {
        let plugin = synth()
            .to_xml()
            .render(&XmlStyle::new().one_line().no_declaration());
        let entry = |attributes: &str| format!("<SOUND {attributes}>{plugin}</SOUND>");
        let text = format!(
            "<GENERATOR_SOUNDS version=\"1\">{}{}{}{}{}{}{}</GENERATOR_SOUNDS>",
            // 808 cowbell is a lead now; the note is clamped; channel clamped; 3 notes kept.
            entry(
                "name=\"808 Cowbell\" role=\"808\" program=\"2\" note=\"200\" auditionChannel=\"40\" auditionNotes=\"1,x,2,3,4\" state=\"\""
            ),
            // A program rendered at another note than its trigger keeps its preview only if equal.
            entry(
                "name=\"Old\" role=\"Lead\" program=\"1\" note=\"60\" state=\"\" preview=\"../x.wav\""
            ),
            // Unknown role, empty name, neither program nor state, damaged state: dropped.
            entry("name=\"A\" role=\"Drums\" program=\"0\""),
            entry("name=\"\" role=\"Lead\" program=\"0\""),
            entry("name=\"B\" role=\"Lead\" program=\"-1\" state=\"\""),
            entry("name=\"C\" role=\"Lead\" program=\"-1\" state=\"abc\""),
            "<SOUND name=\"D\" role=\"Lead\" program=\"0\"/>",
        );
        let sounds = parse(&text, Path::new("cat"));
        assert_eq!(sounds.len(), 2, "{sounds:?}");
        assert_eq!(sounds[0].role, Role::Lead);
        assert_eq!(sounds[0].note, 127);
        assert_eq!(sounds[0].audition_channel, 16);
        assert_eq!(sounds[0].audition_notes, [1, 2, 3]);
        assert_eq!(sounds[1].preview, None, "only sibling names");
        assert!(parse("<OTHER/>", Path::new("")).is_empty());
        assert!(parse("not xml", Path::new("")).is_empty());
    }
}
