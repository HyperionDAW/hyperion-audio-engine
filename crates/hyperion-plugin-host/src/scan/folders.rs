//! Where a scan looks: the formats' default folders, the classic Windows VST3 folders and the
//! user's custom folders, and the candidate
//! files found in them.

use std::path::{Path, PathBuf};

use crate::{ClapFormat, PluginFormat, PluginFormatKind, Vst3Format};

/// One folder of the scan, as the scanner's folder menu lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchFolder {
    /// The folder.
    pub path: PathBuf,
    /// Listed in `custom_folders.txt` (only these can be removed from the list).
    pub custom: bool,
}

/// VST3 folders the legacy scanner added on Windows besides the format defaults: the 64-bit
/// common VST3 folder, its `Waves` subfolder, `Program Files\VST3` and the per-user
/// `Programs\Common\VST3` next to the roaming application data. Empty on other platforms.
pub fn classic_vst3_folders() -> Vec<PathBuf> {
    let mut folders = Vec::new();
    if cfg!(target_os = "windows") {
        folders.push(PathBuf::from(r"C:\Program Files\Common Files\VST3"));
        folders.push(PathBuf::from(r"C:\Program Files\Common Files\VST3\Waves"));
        folders.push(PathBuf::from(r"C:\Program Files\VST3"));
        if let Some(parent) = std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .and_then(|roaming| PathBuf::from(roaming).parent().map(Path::to_path_buf))
        {
            folders.push(
                parent
                    .join("Local")
                    .join("Programs")
                    .join("Common")
                    .join("VST3"),
            );
        }
    }
    folders
}

/// The scan folders: VST3 and CLAP defaults, then [`classic_vst3_folders`], then the LV2
/// defaults where LV2 is scanned (Linux with `lv2-lilv`), then the trimmed, non-blank `custom`
/// entries. A folder already listed (same text, ignoring case) is not repeated.
pub fn search_folders(custom: &[String]) -> Vec<SearchFolder> {
    let mut defaults = Vst3Format::new().default_search_paths();
    defaults.extend(ClapFormat::new().default_search_paths());
    defaults.extend(classic_vst3_folders());
    if cfg!(all(target_os = "linux", feature = "lv2-lilv")) {
        defaults.extend(crate::lv2::default_search_paths());
    }
    search_folders_with(&defaults, custom)
}

/// [`search_folders`] with the given defaults.
pub fn search_folders_with(defaults: &[PathBuf], custom: &[String]) -> Vec<SearchFolder> {
    let custom_paths: Vec<&str> = custom
        .iter()
        .map(|c| c.trim())
        .filter(|c| !c.is_empty())
        .collect();
    let mut folders: Vec<SearchFolder> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let candidates = defaults
        .iter()
        .cloned()
        .chain(custom_paths.iter().map(PathBuf::from));
    for path in candidates {
        let key = path.to_string_lossy().to_lowercase();
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let text = path.to_string_lossy();
        let custom = custom_paths.iter().any(|c| *c == text);
        folders.push(SearchFolder { path, custom });
    }
    folders
}

/// Deepest folder level walked below a search folder (guards against link loops).
const MAX_DEPTH: usize = 32;

/// The candidate files of `format` in `folders`, searched recursively: `.vst3` files and
/// bundles (a bundle is not searched further), `.clap` files (bundles on macOS). Entries of one
/// folder come in name order; a candidate already found (same text, ignoring case) is not
/// repeated. Missing or unreadable folders are skipped. Candidates are not filtered further:
/// [`crate::scan::IsolatedScanner::scan_file`] rejects the ones that are not hostable (for the
/// report). LV2 candidates are plugin URIs, not files: the URIs declared by the bundles in (or
/// directly inside) `folders` ([`crate::lv2::Lv2Format::plugin_uris`]; Linux with the `lilv`
/// backend, empty elsewhere). The worker resolves a URI among the standard LV2 locations, as the
/// legacy worker did. Other formats have no candidates (empty).
pub fn find_candidates(folders: &[PathBuf], format: PluginFormatKind) -> Vec<PathBuf> {
    find_candidates_while(folders, format, &|| true)
}

/// [`find_candidates`] that stops walking as soon as `keep_going` says no (a cancelled scan
/// must not wait for a huge or slow folder); what was found until then is returned.
pub fn find_candidates_while(
    folders: &[PathBuf],
    format: PluginFormatKind,
    keep_going: &dyn Fn() -> bool,
) -> Vec<PathBuf> {
    let extension = match format {
        PluginFormatKind::Vst3 => "vst3",
        PluginFormatKind::Clap => "clap",
        PluginFormatKind::Lv2 if keep_going() => {
            return crate::lv2::Lv2Format::new()
                .plugin_uris(folders)
                .into_iter()
                .map(PathBuf::from)
                .collect();
        }
        _ => return Vec::new(),
    };
    let mut found = Vec::new();
    let mut seen = Vec::new();
    for folder in folders {
        let mut links = Vec::new();
        walk(
            folder, extension, 0, &mut found, &mut seen, &mut links, keep_going,
        );
    }
    found
}

/// `links`: the real folder each link on the way down to `folder` is in. A link that leads back
/// to one of them, or above, is not followed: it holds nothing new, and two such links in one
/// folder would double the work at every level.
fn walk(
    folder: &Path,
    extension: &str,
    depth: usize,
    found: &mut Vec<PathBuf>,
    seen: &mut Vec<String>,
    links: &mut Vec<PathBuf>,
    keep_going: &dyn Fn() -> bool,
) {
    if !keep_going() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    let mut entries: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort_by_key(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()));
    for path in entries {
        if !keep_going() {
            return;
        }
        let matches = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case(extension));
        if matches {
            let key = path.to_string_lossy().to_lowercase();
            if !seen.contains(&key) {
                seen.push(key);
                found.push(path);
            }
        } else if path.is_dir() && depth < MAX_DEPTH {
            let link = path.is_symlink();
            if link {
                let (Ok(here), Ok(target)) = (folder.canonicalize(), path.canonicalize()) else {
                    continue;
                };
                if here.starts_with(&target) || links.iter().any(|l| l.starts_with(&target)) {
                    continue;
                }
                links.push(here);
            }
            walk(&path, extension, depth + 1, found, seen, links, keep_going);
            if link {
                links.pop();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_then_custom_without_repeats() {
        let defaults = [PathBuf::from(r"C:\A\VST3"), PathBuf::from(r"C:\B\CLAP")];
        let custom = [
            "  D:\\Mine  ".to_owned(),
            String::new(),
            "c:\\a\\vst3".to_owned(),
            "D:\\Mine".to_owned(),
            "C:\\B\\CLAP".to_owned(),
        ];
        let folders = search_folders_with(&defaults, &custom);
        let paths: Vec<_> = folders.iter().map(|f| f.path.clone()).collect();
        assert_eq!(
            paths,
            [
                PathBuf::from(r"C:\A\VST3"),
                PathBuf::from(r"C:\B\CLAP"),
                PathBuf::from(r"D:\Mine"),
            ]
        );
        let custom: Vec<_> = folders.iter().map(|f| f.custom).collect();
        assert_eq!(
            custom,
            [false, true, true],
            "a default also listed as custom"
        );
    }

    #[test]
    fn classic_folders_follow_the_platform() {
        let folders = classic_vst3_folders();
        if cfg!(target_os = "windows") {
            assert!(folders.contains(&PathBuf::from(r"C:\Program Files\VST3")));
            assert!(folders.contains(&PathBuf::from(r"C:\Program Files\Common Files\VST3\Waves")));
            let all = search_folders(&[]);
            assert!(all.iter().all(|f| !f.custom));
            assert!(all.iter().any(|f| f.path.ends_with("VST3")));
            assert!(all.iter().any(|f| f.path.ends_with("CLAP")));
        } else {
            assert!(folders.is_empty());
        }
    }

    /// Makes `link` lead to the folder `target`; `false` when this system does not let us.
    fn link_folder(target: &Path, link: &Path) -> bool {
        #[cfg(windows)]
        {
            // A junction needs no special right, a symbolic link does.
            std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .args([link, target])
                .output()
                .is_ok_and(|o| o.status.success())
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
    }

    #[test]
    fn links_are_followed_once_and_never_back_up() {
        let root = std::env::temp_dir().join(format!("hyp-scan-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let folder = root.join("plugins");
        let vendor = folder.join("Vendor");
        let other = root.join("other");
        std::fs::create_dir_all(&vendor).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(vendor.join("a.clap"), b"").unwrap();
        std::fs::write(other.join("b.clap"), b"").unwrap();
        // Two links back up in one folder double the walk at every level when followed, and a
        // third way leads back over a folder outside.
        let made = link_folder(&folder, &vendor.join("up1"))
            && link_folder(&folder, &vendor.join("up2"))
            && link_folder(&other, &folder.join("linked"))
            && link_folder(&folder, &other.join("back"));
        if made {
            let found = find_candidates(std::slice::from_ref(&folder), PluginFormatKind::Clap);
            assert_eq!(
                found,
                [folder.join("linked").join("b.clap"), vendor.join("a.clap")]
            );
        }
        for link in [
            vendor.join("up1"),
            vendor.join("up2"),
            folder.join("linked"),
            other.join("back"),
        ] {
            let _ = std::fs::remove_dir(&link).or_else(|_| std::fs::remove_file(&link));
        }
        std::fs::remove_dir_all(&root).unwrap();
        assert!(made, "the links could not be made");
    }

    #[test]
    fn candidates_are_found_recursively() {
        let root = std::env::temp_dir().join(format!("hyp-scan-folders-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let deep = root.join("Vendor").join("Sub");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(root.join("b.vst3"), b"").unwrap();
        std::fs::write(root.join("A.VST3"), b"").unwrap();
        std::fs::write(root.join("notes.txt"), b"").unwrap();
        std::fs::write(deep.join("c.clap"), b"").unwrap();
        let bundle = root.join("Vendor").join("Bundle.vst3");
        std::fs::create_dir_all(bundle.join("Contents").join("x86_64-win")).unwrap();
        std::fs::write(
            bundle
                .join("Contents")
                .join("x86_64-win")
                .join("Bundle.vst3"),
            b"",
        )
        .unwrap();
        let missing = root.join("missing");

        let vst3 = find_candidates(
            &[missing.clone(), root.clone(), root.join("Vendor")],
            PluginFormatKind::Vst3,
        );
        assert_eq!(
            vst3,
            [root.join("A.VST3"), root.join("b.vst3"), bundle.clone()],
            "name order, bundle not entered, no repeats"
        );
        let clap = find_candidates(std::slice::from_ref(&root), PluginFormatKind::Clap);
        assert_eq!(clap, [deep.join("c.clap")]);
        assert!(find_candidates(std::slice::from_ref(&root), PluginFormatKind::Lv2).is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
