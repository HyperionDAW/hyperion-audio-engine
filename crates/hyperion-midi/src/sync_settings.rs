//! `midi_sync.xml` compatible sync settings, and the hardware pad layouts.
//!
//! The file format is the legacy one: a root element (written as `HyperionMidiSync`) with the
//! attributes `mode` (0 Off, 1 SendClock, 2 FollowClock), `padLayout` (0 Chromatic, 1 MpcClassic),
//! `clockOffsetMs` (-100..=100), `autoEnableNewInputs`, and one `KnownMidiInput id="..."` child per
//! input the app has already offered to the user. Reading and writing go through
//! `hyperion_compat::xml::XmlTag`, so the file is byte-identical to what the old writer
//! produced (header, CRLF line ends, attribute wrapping, number format) and reading is as
//! forgiving as the old reader: missing or malformed attributes fall back to their defaults and
//! numbers are clamped.

use core::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use hyperion_compat::number::spell_f64;
use hyperion_compat::text::decode_text;
use hyperion_compat::xml::{XmlStyle, XmlTag};

/// What the app does with MIDI clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncMode {
    /// Ignore sync traffic.
    #[default]
    Off,
    /// Send clock/transport to the output port.
    SendClock,
    /// Follow an external master.
    FollowClock,
}

impl SyncMode {
    const fn code(self) -> i32 {
        match self {
            Self::Off => 0,
            Self::SendClock => 1,
            Self::FollowClock => 2,
        }
    }

    const fn from_code(v: i32) -> Self {
        match v {
            1 => Self::SendClock,
            2 => Self::FollowClock,
            _ => Self::Off,
        }
    }
}

/// How a hardware pad grid numbers its 16 pads. Drum Pads are chromatic (pad 1 = C1 = 36); the
/// MPC "Classic" factory map is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PadLayout {
    /// Pad `n` = note `36 + n`.
    #[default]
    Chromatic,
    /// MPC Classic factory notes.
    MpcClassic,
}

/// MPC Classic notes for pads A01..A16 (bottom-left to top-right).
pub const MPC_CLASSIC_PAD_NOTES: [u8; 16] = [
    37, 36, 42, 82, 40, 38, 46, 44, 48, 47, 45, 43, 49, 55, 51, 53,
];

impl PadLayout {
    const fn code(self) -> i32 {
        match self {
            Self::Chromatic => 0,
            Self::MpcClassic => 1,
        }
    }

    const fn from_code(v: i32) -> Self {
        if v == 1 {
            Self::MpcClassic
        } else {
            Self::Chromatic
        }
    }

    /// The chromatic Drum Pad note a hardware pad note stands for: pad `n` of the hardware
    /// layout becomes `36 + n`. Notes outside the layout pass unchanged.
    #[allow(clippy::cast_possible_truncation, reason = "the pad index is below 16")]
    pub fn pad_note_for(self, note: u8) -> u8 {
        if self == Self::MpcClassic
            && let Some(pad) = MPC_CLASSIC_PAD_NOTES.iter().position(|n| *n == note)
        {
            return 36 + pad as u8;
        }
        note
    }
}

/// Sync settings.
#[derive(Debug, Clone, PartialEq)]
pub struct SyncSettings {
    /// Sync mode.
    pub mode: SyncMode,
    /// Hardware pad layout.
    pub pad_layout: PadLayout,
    /// Clock offset in ms, positive = clocks later (-100..=100).
    pub clock_offset_ms: f64,
    /// Open never-seen MIDI inputs automatically.
    pub auto_enable_new_inputs: bool,
    /// Ids of inputs already offered to the user.
    pub known_midi_inputs: Vec<String>,
}

impl Default for SyncSettings {
    fn default() -> Self {
        Self {
            mode: SyncMode::Off,
            pad_layout: PadLayout::Chromatic,
            clock_offset_ms: 0.0,
            auto_enable_new_inputs: true,
            known_midi_inputs: Vec::new(),
        }
    }
}

/// The XML could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsError(pub String);

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid midi_sync.xml: {}", self.0)
    }
}

impl std::error::Error for SettingsError {}

impl SyncSettings {
    /// Parses the XML text.
    ///
    /// # Errors
    /// [`SettingsError`] when the text is not well-formed XML.
    pub fn from_xml(xml: &str) -> Result<Self, SettingsError> {
        let root = XmlTag::parse(xml).map_err(|e| SettingsError(e.to_string()))?;
        let mut known: Vec<String> = Vec::new();
        for child in root.tags().filter(|c| c.is_named("KnownMidiInput")) {
            let id = child.attr_or_empty("id").to_owned();
            if !known.contains(&id) {
                known.push(id);
            }
        }
        Ok(Self {
            mode: SyncMode::from_code(root.attr_int("mode", 0).clamp(0, 2)),
            pad_layout: PadLayout::from_code(root.attr_int("padLayout", 0).clamp(0, 1)),
            clock_offset_ms: root.attr_f64("clockOffsetMs", 0.0).clamp(-100.0, 100.0),
            auto_enable_new_inputs: root.attr_flag("autoEnableNewInputs", true),
            known_midi_inputs: known,
        })
    }

    /// Parses the raw bytes of the file (encoding detected like the old reader: UTF-8, UTF-16
    /// with byte order mark, or the system code page).
    ///
    /// # Errors
    /// [`SettingsError`] when the text is not well-formed XML.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SettingsError> {
        Self::from_xml(&decode_text(bytes))
    }

    /// The document as the old app wrote it.
    pub fn to_element(&self) -> XmlTag {
        let mut xml = XmlTag::new("HyperionMidiSync");
        xml.put_int_attr("mode", i64::from(self.mode.code()));
        xml.put_int_attr("padLayout", i64::from(self.pad_layout.code()));
        xml.put_attr("clockOffsetMs", spell_f64(self.clock_offset_ms, 0));
        xml.put_int_attr(
            "autoEnableNewInputs",
            i64::from(self.auto_enable_new_inputs),
        );
        for id in &self.known_midi_inputs {
            let mut child = XmlTag::new("KnownMidiInput");
            child.put_attr("id", id.as_str());
            xml.push_tag(child);
        }
        xml
    }

    /// Writes the file text (legacy XML text: header, CRLF line ends).
    pub fn to_xml(&self) -> String {
        self.to_element().render(&XmlStyle::new())
    }

    /// Reads the settings file. `Ok(None)` when it does not exist (a first run opens every
    /// input).
    ///
    /// # Errors
    /// [`SettingsError`] when the file exists but cannot be read or is not well-formed XML.
    pub fn load(path: &Path) -> Result<Option<Self>, SettingsError> {
        match std::fs::read(path) {
            Ok(bytes) => Self::from_bytes(&bytes).map(Some),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(SettingsError(format!("{}: {e}", path.display()))),
        }
    }

    /// Writes the settings file, creating its folder. The text goes to a new file next to it that
    /// then takes its place, so a failed write leaves the old settings whole.
    ///
    /// # Errors
    /// [`SettingsError`] when the folder or file cannot be written.
    pub fn save(&self, path: &Path) -> Result<(), SettingsError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| SettingsError(format!("{}: {e}", parent.display())))?;
        }
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut temp = path.as_os_str().to_owned();
        temp.push(format!(
            ".{}.{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let temp = PathBuf::from(temp);
        let result =
            std::fs::write(&temp, self.to_xml()).and_then(|()| std::fs::rename(&temp, path));
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result.map_err(|e| SettingsError(format!("{}: {e}", path.display())))
    }

    /// Records that `id` was offered to the user; returns `true` if it was new.
    pub fn remember_input(&mut self, id: &str) -> bool {
        if self.known_midi_inputs.iter().any(|k| k == id) {
            false
        } else {
            self.known_midi_inputs.push(id.to_owned());
            true
        }
    }
}

/// File name of the sync settings.
pub const SETTINGS_FILE_NAME: &str = "midi_sync.xml";

/// Resolves `midi_sync.xml` in `settings_dir`. When it does not exist there but a copy exists in
/// `legacy_settings_dir` (macOS builds before the user-content move kept it under
/// `UserContent/Settings`), that copy is copied over first, as the old app did. A failed copy is
/// not an error: the app then starts with defaults, like the old one.
pub fn resolve_settings_file(settings_dir: &Path, legacy_settings_dir: Option<&Path>) -> PathBuf {
    let file = settings_dir.join(SETTINGS_FILE_NAME);
    if let Some(legacy_dir) = legacy_settings_dir {
        let legacy = legacy_dir.join(SETTINGS_FILE_NAME);
        if !file.is_file() && legacy != file && legacy.is_file() {
            let _ = std::fs::create_dir_all(settings_dir);
            let _ = std::fs::copy(&legacy, &file);
        }
    }
    file
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_all_fields() {
        let s = SyncSettings {
            mode: SyncMode::FollowClock,
            pad_layout: PadLayout::MpcClassic,
            clock_offset_ms: -12.5,
            auto_enable_new_inputs: false,
            known_midi_inputs: vec!["Launchkey Mini".into(), "usb#a&b".into(), "q\"uote".into()],
        };
        let xml = s.to_xml();
        assert!(xml.contains("<KnownMidiInput id=\"q&quot;uote\"/>"));
        assert_eq!(SyncSettings::from_xml(&xml).unwrap(), s);
        let d = SyncSettings::default();
        assert_eq!(SyncSettings::from_xml(&d.to_xml()).unwrap(), d);
    }

    #[test]
    fn reads_legacy_files_leniently() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<HyperionMidiSync mode="2" padLayout="1" clockOffsetMs="250.0" autoEnableNewInputs="0">
  <KnownMidiInput id="A"/>
  <KnownMidiInput id="A"/>
  <KnownMidiInput id="B"/>
  <Other/>
</HyperionMidiSync>"#;
        let s = SyncSettings::from_xml(xml).unwrap();
        assert_eq!(s.mode, SyncMode::FollowClock);
        assert_eq!(s.pad_layout, PadLayout::MpcClassic);
        assert!((s.clock_offset_ms - 100.0).abs() < f64::EPSILON, "clamped");
        assert!(!s.auto_enable_new_inputs);
        assert_eq!(s.known_midi_inputs, ["A", "B"]);
        // Missing attributes take their defaults; junk and out-of-range numbers are tolerated.
        let s = SyncSettings::from_xml("<HyperionMidiSync mode=\"-3\" padLayout=\"x\"/>").unwrap();
        assert_eq!(s.mode, SyncMode::Off);
        // Out-of-range values clamp to the valid range like the old reader; they do not reset.
        let s = SyncSettings::from_xml("<HyperionMidiSync mode=\"9\"/>").unwrap();
        assert_eq!(s.mode, SyncMode::FollowClock);
        assert_eq!(s.pad_layout, PadLayout::Chromatic);
        assert!(s.auto_enable_new_inputs);
        assert!(SyncSettings::from_xml("not xml").is_err());
    }

    #[test]
    fn writes_the_legacy_attribute_layout() {
        let s = SyncSettings::default();
        assert_eq!(
            s.to_xml(),
            concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n\r\n",
                "<HyperionMidiSync mode=\"0\" padLayout=\"0\" clockOffsetMs=\"0.0\" ",
                "autoEnableNewInputs=\"1\"/>\r\n"
            )
        );
        // Bytes read back from disk decode too (UTF-8 with BOM, as other tools may save it).
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(s.to_xml().as_bytes());
        assert_eq!(SyncSettings::from_bytes(&bytes).unwrap(), s);
    }

    #[test]
    fn mpc_classic_pads_map_to_chromatic_drum_pads() {
        for (pad, note) in MPC_CLASSIC_PAD_NOTES.iter().enumerate() {
            let expect = 36 + u8::try_from(pad).unwrap();
            assert_eq!(PadLayout::MpcClassic.pad_note_for(*note), expect);
            assert_eq!(PadLayout::Chromatic.pad_note_for(*note), *note);
        }
        assert_eq!(PadLayout::MpcClassic.pad_note_for(60), 60);
    }

    #[test]
    fn remember_input_is_idempotent() {
        let mut s = SyncSettings::default();
        assert!(s.remember_input("X"));
        assert!(!s.remember_input("X"));
        assert_eq!(s.known_midi_inputs.len(), 1);
    }

    #[test]
    fn file_round_trip_and_legacy_copy() {
        let dir = std::env::temp_dir().join(format!("hyp-midi-sync-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let settings_dir = dir.join("Settings");
        let legacy_dir = dir.join("UserContent").join("Settings");
        let missing = resolve_settings_file(&settings_dir, Some(&legacy_dir));
        assert_eq!(SyncSettings::load(&missing).unwrap(), None);

        let mut s = SyncSettings {
            mode: SyncMode::FollowClock,
            ..SyncSettings::default()
        };
        s.remember_input("in-1");
        s.save(&legacy_dir.join(SETTINGS_FILE_NAME)).unwrap();
        let file = resolve_settings_file(&settings_dir, Some(&legacy_dir));
        assert_eq!(file, settings_dir.join(SETTINGS_FILE_NAME));
        assert_eq!(SyncSettings::load(&file).unwrap(), Some(s.clone()));

        // An existing file is never overwritten by the legacy copy.
        let newer = SyncSettings::default();
        newer.save(&file).unwrap();
        let file = resolve_settings_file(&settings_dir, Some(&legacy_dir));
        assert_eq!(SyncSettings::load(&file).unwrap(), Some(newer));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saving_replaces_the_file_in_one_step() {
        let dir = std::env::temp_dir().join(format!("hyperion_sync_save_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("Settings").join(SETTINGS_FILE_NAME);
        let s = SyncSettings {
            mode: SyncMode::SendClock,
            ..SyncSettings::default()
        };
        s.save(&path).unwrap();
        SyncSettings::default().save(&path).unwrap();
        assert_eq!(
            SyncSettings::load(&path).unwrap(),
            Some(SyncSettings::default())
        );
        // The old file is replaced, not written into: a second name for it keeps the old text.
        let second = dir.join("second.xml");
        std::fs::hard_link(&path, &second).unwrap();
        s.save(&path).unwrap();
        assert_eq!(
            SyncSettings::load(&second).unwrap(),
            Some(SyncSettings::default())
        );
        assert_eq!(SyncSettings::load(&path).unwrap(), Some(s.clone()));
        // A place that cannot be written leaves nothing behind.
        let blocked = dir.join("blocked");
        std::fs::create_dir_all(blocked.join("in the way")).unwrap();
        assert!(s.save(&blocked).is_err());
        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .chain(std::fs::read_dir(dir.join("Settings")).unwrap())
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            ["Settings", "blocked", "midi_sync.xml", "second.xml"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
