#![allow(clippy::unwrap_used)]

use std::path::PathBuf;

use super::*;

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn dir(name: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("hyperion-file-guard-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

#[test]
fn the_same_file_is_found_through_links_and_spellings() {
    let d = dir("same");
    let a = d.0.join("song.wav");
    std::fs::write(&a, b"audio").unwrap();
    assert!(same_file(&a, &a));
    // Another spelling of the same path.
    let dotted = d.0.join(".").join("song.wav");
    assert!(same_file(&a, &dotted));
    // A hard link is the same file (the legacy check compares the file identifier).
    let link = d.0.join("link.wav");
    std::fs::hard_link(&a, &link).unwrap();
    assert!(same_file(&a, &link));
    // A copy is not.
    let copy = d.0.join("copy.wav");
    std::fs::copy(&a, &copy).unwrap();
    assert!(!same_file(&a, &copy));
    // A missing file is the same only as its own path.
    let missing = d.0.join("missing.wav");
    assert!(same_file(&missing, &missing));
    assert!(!same_file(&a, &missing));
    assert!(!same_file(Path::new(""), Path::new("")));
}

#[test]
fn a_watch_sees_edits_replacements_and_removal() {
    let d = dir("watch");
    let src = d.0.join("source.wav");
    std::fs::write(&src, b"original").unwrap();
    let watch = SourceWatch::new(&src).unwrap();
    assert_eq!(watch.path(), src);
    assert!(watch.unchanged());

    // A different size.
    std::fs::write(&src, b"longer content").unwrap();
    assert!(!watch.unchanged());

    // Same size, later modification time.
    std::fs::write(&src, b"original").unwrap();
    let watch = SourceWatch::new(&src).unwrap();
    std::fs::write(&src, b"ORIGINAL").unwrap();
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
    std::fs::File::options()
        .write(true)
        .open(&src)
        .unwrap()
        .set_modified(later)
        .unwrap();
    assert!(!watch.unchanged());

    // Replaced by another file with the same size and time: the identity differs.
    std::fs::write(&src, b"original").unwrap();
    let watch = SourceWatch::new(&src).unwrap();
    let modified = std::fs::metadata(&src).unwrap().modified().unwrap();
    let other = d.0.join("other.wav");
    std::fs::write(&other, b"original").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&other)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    std::fs::remove_file(&src).unwrap();
    std::fs::rename(&other, &src).unwrap();
    assert_eq!(std::fs::metadata(&src).unwrap().len(), 8);
    assert!(!watch.unchanged(), "a replaced file is not the watched one");

    // Removed.
    std::fs::remove_file(&src).unwrap();
    assert!(!watch.unchanged());
    assert_eq!(SourceWatch::new(&src).unwrap_err(), MSG_SOURCE_GONE);
    assert_eq!(SourceWatch::new(&d.0).unwrap_err(), MSG_SOURCE_GONE);
}

#[test]
fn the_commit_check_refuses_a_changed_source_or_an_aliased_output() {
    let d = dir("commit");
    let src = d.0.join("source.wav");
    std::fs::write(&src, b"original").unwrap();
    let out = d.0.join("master.wav");
    let watch = SourceWatch::new(&src).unwrap();
    assert_eq!(watch.check_before_commit(&out), Ok(()));
    // The output path now links to the source.
    std::fs::hard_link(&src, &out).unwrap();
    assert_eq!(watch.check_before_commit(&out), Err(MSG_ALIASES));
    std::fs::remove_file(&out).unwrap();
    std::fs::write(&src, b"changed!!").unwrap();
    assert_eq!(watch.check_before_commit(&out), Err(MSG_SOURCE_CHANGED));
}
