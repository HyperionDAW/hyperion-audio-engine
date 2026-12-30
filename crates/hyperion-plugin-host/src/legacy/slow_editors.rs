//! Plug-ins whose first editor open is slow, `PluginDatabase\slow_plugin_editors.txt`.
//!
//! One legacy identifier string ([`crate::legacy::CatalogueEntry::slot_identifier`])
//! per line. The legacy host read the lines trimmed, without blank ones, and wrote them joined
//! with CRLF and a final CRLF. An editor whose first open took at least
//! [`SLOW_FIRST_OPEN`] is added; a warm-up ([`crate::warmup`]) that turns out quick removes the
//! plug-in again (for example after a plug-in update). A quick first open never removes one: it
//! may be the warmed-up instance.

use std::io;
use std::path::Path;
use std::time::Duration;

/// File name inside the plug-in database folder.
pub const FILE_NAME: &str = "slow_plugin_editors.txt";
/// A first editor open at least this long marks the plug-in as slow.
pub const SLOW_FIRST_OPEN: Duration = Duration::from_millis(2000);

/// The slow-editor registry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlowEditorList {
    keys: Vec<String>,
}

impl SlowEditorList {
    /// The registry in the file's text: trimmed lines, blank ones skipped.
    pub fn parse(text: &str) -> Self {
        Self {
            keys: text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .collect(),
        }
    }

    /// The file text: every identifier followed by CRLF.
    pub fn encode(&self) -> String {
        self.keys.iter().map(|k| format!("{k}\r\n")).collect()
    }

    /// Reads the registry; a missing file is an empty registry.
    ///
    /// # Errors
    /// Any read error other than a missing file, or text that is not UTF-8.
    pub fn load(path: &Path) -> io::Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => String::from_utf8(bytes)
                .map(|text| Self::parse(&text))
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    /// Replaces the file with the registry (atomic, no backup).
    ///
    /// # Errors
    /// The write or the final rename failed.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        super::known_plugins::atomic_replace_data(path, self.encode().as_bytes(), false)
    }

    /// The listed identifiers.
    pub fn keys(&self) -> &[String] {
        &self.keys
    }

    /// `true` when the plug-in's editor is known to be slow (warm it up after loading).
    pub fn contains(&self, identifier: &str) -> bool {
        self.keys.iter().any(|k| k == identifier)
    }

    /// The editor window's first open of an instance took `elapsed`: a slow one adds the
    /// plug-in. `true` when the registry changed (save it).
    pub fn note_first_open(&mut self, identifier: &str, elapsed: Duration) -> bool {
        if elapsed < SLOW_FIRST_OPEN || self.contains(identifier) {
            return false;
        }
        self.keys.push(identifier.to_owned());
        true
    }

    /// A warm-up of the plug-in took `elapsed`: a quick one removes it. `true` when the
    /// registry changed (save it).
    pub fn note_warm_up(&mut self, identifier: &str, elapsed: Duration) -> bool {
        if elapsed >= SLOW_FIRST_OPEN || !self.contains(identifier) {
            return false;
        }
        self.keys.retain(|k| k != identifier);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLOW: &str = "VST3-Big Synth-1a2b3c4d-5e6f7a8b";

    #[test]
    fn text_layout() {
        let list = SlowEditorList::parse("  A-1  \r\n\r\nB-2\n   \nC-3");
        assert_eq!(list.keys(), ["A-1", "B-2", "C-3"]);
        assert_eq!(list.encode(), "A-1\r\nB-2\r\nC-3\r\n");
        assert_eq!(SlowEditorList::default().encode(), "");
    }

    #[test]
    fn slow_first_opens_add_and_quick_warm_ups_remove() {
        let mut list = SlowEditorList::default();
        assert!(!list.note_first_open(SLOW, Duration::from_millis(1999)));
        assert!(list.note_first_open(SLOW, SLOW_FIRST_OPEN));
        assert!(
            !list.note_first_open(SLOW, Duration::from_secs(15)),
            "listed once"
        );
        assert!(list.contains(SLOW));
        assert!(
            !list.note_warm_up(SLOW, Duration::from_secs(3)),
            "still slow"
        );
        assert!(!list.note_warm_up("other", Duration::ZERO));
        assert!(list.note_warm_up(SLOW, Duration::from_millis(300)));
        assert!(!list.contains(SLOW));
    }

    #[test]
    fn file_round_trip() {
        let dir = std::env::temp_dir().join(format!("hyp-slow-editors-{}", std::process::id()));
        let path = dir.join(FILE_NAME);
        assert_eq!(
            SlowEditorList::load(&path).unwrap(),
            SlowEditorList::default()
        );
        let mut list = SlowEditorList::default();
        list.note_first_open(SLOW, Duration::from_secs(12));
        list.save(&path).unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            format!("{SLOW}\r\n").into_bytes()
        );
        assert_eq!(SlowEditorList::load(&path).unwrap(), list);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
