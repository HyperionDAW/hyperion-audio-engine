//! The user's extra scan folders, `PluginDatabase\custom_folders.txt`.
//!
//! One folder per line. The legacy scanner read the lines as they are (split on `\n` or
//! `\r\n`) and wrote them joined with CRLF, without a trailing line break, through an atomic
//! replace. Blank lines and surrounding spaces are kept in the file; the search-folder list
//! ([`crate::scan::search_folders`]) trims entries and skips blank ones.

use std::io;
use std::path::Path;

/// File name inside the plug-in database folder.
pub const FILE_NAME: &str = "custom_folders.txt";

/// The folders in the file's text (`\n` or `\r\n` line breaks).
pub fn parse(text: &str) -> Vec<String> {
    text.lines().map(str::to_owned).collect()
}

/// The file text for `folders`: joined with CRLF, no trailing line break.
pub fn encode(folders: &[String]) -> String {
    folders.join("\r\n")
}

/// Reads the folder list; a missing file is an empty list.
///
/// # Errors
/// Any read error other than a missing file, or text that is not UTF-8.
pub fn load(path: &Path) -> io::Result<Vec<String>> {
    match std::fs::read(path) {
        Ok(bytes) => String::from_utf8(bytes)
            .map(|text| parse(&text))
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Replaces the file with `folders` (atomic, no backup).
///
/// # Errors
/// The write or the final rename failed.
pub fn save(path: &Path, folders: &[String]) -> io::Result<()> {
    super::known_plugins::atomic_replace_data(path, encode(folders).as_bytes(), false)
}

/// Adds `folder` unless the exact string is already listed; `true` when it was added.
pub fn add(folders: &mut Vec<String>, folder: &str) -> bool {
    if folders.iter().any(|f| f == folder) {
        return false;
    }
    folders.push(folder.to_owned());
    true
}

/// Removes every entry equal to `folder`; `true` when one was removed.
pub fn remove(folders: &mut Vec<String>, folder: &str) -> bool {
    let before = folders.len();
    folders.retain(|f| f != folder);
    folders.len() != before
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_round_trips_with_crlf() {
        let folders = parse("D:\\Plugins\r\nE:\\VST3\n  F:\\Spaced  \r\n\r\nG:\\Last");
        assert_eq!(
            folders,
            ["D:\\Plugins", "E:\\VST3", "  F:\\Spaced  ", "", "G:\\Last"]
        );
        assert_eq!(
            encode(&folders),
            "D:\\Plugins\r\nE:\\VST3\r\n  F:\\Spaced  \r\n\r\nG:\\Last"
        );
        assert_eq!(
            parse("D:\\Plugins\r\n"),
            ["D:\\Plugins"],
            "no trailing entry"
        );
        assert!(parse("").is_empty());
        assert_eq!(encode(&[]), "");
    }

    #[test]
    fn add_and_remove_compare_exact_strings() {
        let mut folders = vec!["D:\\Plugins".to_owned()];
        assert!(!add(&mut folders, "D:\\Plugins"));
        assert!(
            add(&mut folders, "d:\\plugins"),
            "case-sensitive like the legacy list"
        );
        assert!(add(&mut folders, "E:\\VST3"));
        folders.push("E:\\VST3".to_owned());
        assert!(remove(&mut folders, "E:\\VST3"));
        assert_eq!(folders, ["D:\\Plugins", "d:\\plugins"]);
        assert!(!remove(&mut folders, "X:\\"));
    }

    #[test]
    fn file_round_trip() {
        let dir = std::env::temp_dir().join(format!("hyp-custom-folders-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE_NAME);
        assert!(load(&path).unwrap().is_empty(), "missing file");
        let folders = vec!["D:\\Plugins".to_owned(), "E:\\VST3".to_owned()];
        save(&path, &folders).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"D:\\Plugins\r\nE:\\VST3");
        assert_eq!(load(&path).unwrap(), folders);
        std::fs::write(&path, [0xff, 0xfe]).unwrap();
        assert_eq!(load(&path).unwrap_err().kind(), io::ErrorKind::InvalidData);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
