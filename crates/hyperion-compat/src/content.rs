//! Installed content that has no plain file yet.
//!
//! The sound library, the kits and the picture packs are read by path all over the application.
//! Content packs hold thousands of such files in one container, and unpacking them all just to
//! open one sound would cost gigabytes and minutes. This module keeps the paths working without
//! it: the platform layer [`install`]s a [`ContentSource`] that answers for one folder tree, and
//! readers ask here instead of `std::fs`:
//!
//! * [`is_file`], [`is_dir`], [`exists`], [`file_len`], [`read_dir`] see the packed files as if
//!   they were on the disk, merged with the ones that are;
//! * [`read`], [`read_to_string`] and [`open`] read one file straight from its pack;
//! * [`ready`] and [`ready_dir`] write the plain file (or a folder of them) on first use, for
//!   readers that need a real file: memory maps, other processes, copies.
//!
//! Without a source, and for every path the source does not hold, all of them do exactly what
//! `std::fs` does. Everything here may block on the disk: never call it on the audio thread.

use std::collections::HashSet;
use std::fs;
use std::io::{self, BufReader, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::SystemTime;

/// What a path is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A file of this many bytes.
    File(u64),
    /// A folder.
    Folder,
}

/// One item of a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// Full path.
    pub path: PathBuf,
    /// File or folder.
    pub kind: Kind,
    /// When a plain file was last changed; packed files have no time of their own.
    pub modified: Option<SystemTime>,
}

impl Item {
    /// Whether this is a folder.
    #[must_use]
    pub fn is_dir(&self) -> bool {
        self.kind == Kind::Folder
    }

    /// The item's name.
    #[must_use]
    pub fn name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// An open file.
pub trait ContentRead: Read + Seek + Send + Sync {}

impl<T: Read + Seek + Send + Sync> ContentRead for T {}

/// Content behind paths that may have no plain file. `None` from any call: the source does not
/// hold that path, look at the disk.
pub trait ContentSource: Send + Sync {
    /// What `path` is.
    fn kind(&self, path: &Path) -> Option<Kind>;

    /// The items directly in `folder`.
    fn items(&self, folder: &Path) -> Option<Vec<Item>>;

    /// All bytes of a file, checked.
    fn read(&self, path: &Path) -> Option<io::Result<Vec<u8>>>;

    /// A reader that only decodes what is read.
    fn open(&self, path: &Path) -> Option<io::Result<Box<dyn ContentRead>>>;

    /// A number that differs when the bytes of the file differ; 0 for a folder.
    fn version(&self, path: &Path) -> Option<u64> {
        self.kind(path).map(|_| 0)
    }

    /// Makes sure the plain file (or, for a folder, every file below it) is on the disk at `path`.
    fn ready(&self, path: &Path) -> Option<io::Result<()>>;
}

/// Whether a source was ever installed: without one a call costs one atomic load.
static PRESENT: AtomicBool = AtomicBool::new(false);
static SOURCE: RwLock<Option<Arc<dyn ContentSource>>> = RwLock::new(None);
static REVISION: AtomicU64 = AtomicU64::new(0);

/// Installs the process-wide source; it replaces the one before. `None` removes it.
pub fn install(source: Option<Arc<dyn ContentSource>>) {
    let mut slot = SOURCE.write().unwrap_or_else(PoisonError::into_inner);
    PRESENT.store(source.is_some(), Ordering::Release);
    *slot = source;
    REVISION.fetch_add(1, Ordering::Release);
}

/// Counts [`install`] calls: with the size it tells a packed file from another one that was at
/// the same path before, for caches that use the time of a plain file.
#[must_use]
pub fn revision() -> u64 {
    REVISION.load(Ordering::Acquire)
}

/// The size of a packed file; `None` when `path` is not packed (look at the plain file).
#[must_use]
pub fn packed_len(path: &Path) -> Option<u64> {
    match source()?.kind(path)? {
        Kind::File(len) => Some(len),
        Kind::Folder => None,
    }
}

/// The size of a file and a number that changes with its bytes, for the names of caches on the
/// disk: the time a plain file was last changed (milliseconds since 1970), a packed file's own
/// number, which stays the same in every session. `None` when there is no such file.
#[must_use]
pub fn mark(path: &Path) -> Option<(u64, u128)> {
    if let Some(s) = source()
        && let Some(kind) = s.kind(path)
    {
        return match kind {
            Kind::File(len) => Some((len, u128::from(s.version(path).unwrap_or(0)))),
            Kind::Folder => None,
        };
    }
    let meta = fs::metadata(path).ok().filter(fs::Metadata::is_file)?;
    let changed = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok());
    Some((meta.len(), changed.map_or(0, |d| d.as_millis())))
}

/// The installed source.
#[must_use]
pub fn source() -> Option<Arc<dyn ContentSource>> {
    if !PRESENT.load(Ordering::Acquire) {
        return None;
    }
    SOURCE
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// What `path` is, packed or plain; `None` when it does not exist.
#[must_use]
pub fn kind(path: &Path) -> Option<Kind> {
    source().and_then(|s| s.kind(path)).or_else(|| {
        let meta = fs::metadata(path).ok()?;
        if meta.is_dir() {
            Some(Kind::Folder)
        } else {
            meta.is_file().then_some(Kind::File(meta.len()))
        }
    })
}

/// Whether `path` is packed: a plain file there is only a copy, so it is not renamed or deleted.
#[must_use]
pub fn is_packed(path: &Path) -> bool {
    source().is_some_and(|s| s.kind(path).is_some())
}

/// `path` as an [`Item`]; `None` when it does not exist.
#[must_use]
pub fn item(path: &Path) -> Option<Item> {
    let (kind, modified) = match source().and_then(|s| s.kind(path)) {
        Some(kind) => (kind, None),
        None => {
            let meta = fs::metadata(path).ok()?;
            let kind = if meta.is_dir() {
                Kind::Folder
            } else {
                Kind::File(meta.len())
            };
            (kind, meta.modified().ok())
        }
    };
    Some(Item {
        path: path.to_path_buf(),
        kind,
        modified,
    })
}

/// [`Path::is_file`] that also sees packed files.
#[must_use]
pub fn is_file(path: &Path) -> bool {
    matches!(kind(path), Some(Kind::File(_)))
}

/// [`Path::is_dir`] that also sees packed folders.
#[must_use]
pub fn is_dir(path: &Path) -> bool {
    kind(path) == Some(Kind::Folder)
}

/// [`Path::exists`] that also sees packed content.
#[must_use]
pub fn exists(path: &Path) -> bool {
    source().is_some_and(|s| s.kind(path).is_some()) || path.exists()
}

/// The size of a file, packed or plain.
#[must_use]
pub fn file_len(path: &Path) -> Option<u64> {
    match kind(path)? {
        Kind::File(len) => Some(len),
        Kind::Folder => None,
    }
}

/// The items of `folder`: packed ones and plain ones together, each once, by name. A packed file
/// wins over the plain one of the same name.
///
/// # Errors
/// The I/O error of listing the folder when it is on neither side.
pub fn read_dir(folder: &Path) -> io::Result<Vec<Item>> {
    let packed = source().and_then(|s| s.items(folder));
    let plain = fs::read_dir(folder);
    let mut items = match packed {
        Some(items) => items,
        None => {
            return plain.map(|entries| {
                let mut items: Vec<Item> = entries.flatten().filter_map(|e| item_of(&e)).collect();
                items.sort_by(|a, b| a.path.cmp(&b.path));
                items
            });
        }
    };
    let mut seen: HashSet<String> = items.iter().map(|i| i.name().to_lowercase()).collect();
    for entry in plain.into_iter().flatten().flatten() {
        if let Some(item) = item_of(&entry)
            && seen.insert(item.name().to_lowercase())
        {
            items.push(item);
        }
    }
    items.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(items)
}

fn item_of(entry: &fs::DirEntry) -> Option<Item> {
    let path = entry.path();
    let mut meta = entry.metadata().ok()?;
    if meta.is_symlink() {
        meta = fs::metadata(&path).ok()?;
    }
    let kind = if meta.is_dir() {
        Kind::Folder
    } else {
        Kind::File(meta.len())
    };
    Some(Item {
        path,
        kind,
        modified: meta.modified().ok(),
    })
}

/// All bytes of a file, packed or plain.
///
/// # Errors
/// The I/O error of reading it; `InvalidData` when a packed file is damaged.
pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    source()
        .and_then(|s| s.read(path))
        .unwrap_or_else(|| fs::read(path))
}

/// [`read`] as UTF-8 text.
///
/// # Errors
/// As [`read`], and `InvalidData` when it is not UTF-8.
pub fn read_to_string(path: &Path) -> io::Result<String> {
    String::from_utf8(read(path)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Opens a packed file for reading; `None` when `path` is not packed (open the plain file).
#[must_use]
pub fn open_packed(path: &Path) -> Option<io::Result<Box<dyn ContentRead>>> {
    source()?.open(path)
}

/// Opens a file for buffered reading, packed or plain.
///
/// # Errors
/// The I/O error of opening it; `InvalidData` when a packed file is damaged.
pub fn open(path: &Path) -> io::Result<Box<dyn ContentRead>> {
    open_packed(path).unwrap_or_else(|| {
        fs::File::open(path).map(|f| {
            let reader: Box<dyn ContentRead> = Box::new(BufReader::with_capacity(256 * 1024, f));
            reader
        })
    })
}

/// Makes sure a plain file is at `path` before something opens it by name: a packed file is
/// written there on first use. Does nothing for every other path, existing or not.
///
/// # Errors
/// The I/O error of writing it; `InvalidData` when the packed file is damaged.
pub fn ready(path: &Path) -> io::Result<()> {
    source().and_then(|s| s.ready(path)).unwrap_or(Ok(()))
}

/// [`ready`] for a whole folder, for readers that hand the folder to something else. Use it only
/// for small folders and off the UI thread.
///
/// # Errors
/// As [`ready`]; the first failure, after every other file was tried.
pub fn ready_dir(folder: &Path) -> io::Result<()> {
    ready(folder)
}

/// [`fs::copy`] that also copies packed files.
///
/// # Errors
/// The I/O error of reading or writing.
pub fn copy(from: &Path, to: &Path) -> io::Result<u64> {
    match source().and_then(|s| s.read(from)) {
        Some(bytes) => {
            let bytes = bytes?;
            fs::write(to, &bytes)?;
            Ok(bytes.len() as u64)
        }
        None => fs::copy(from, to),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::io::Cursor;

    /// One packed file `root/Kit/packed.wav`.
    struct One(PathBuf);

    impl ContentSource for One {
        fn kind(&self, path: &Path) -> Option<Kind> {
            if path == self.0.join("Kit") {
                Some(Kind::Folder)
            } else {
                (path == self.0.join("Kit").join("packed.wav")).then_some(Kind::File(3))
            }
        }

        fn items(&self, folder: &Path) -> Option<Vec<Item>> {
            (folder == self.0.join("Kit")).then(|| {
                vec![Item {
                    path: folder.join("packed.wav"),
                    kind: Kind::File(3),
                    modified: None,
                }]
            })
        }

        fn read(&self, path: &Path) -> Option<io::Result<Vec<u8>>> {
            matches!(self.kind(path), Some(Kind::File(_))).then(|| Ok(b"abc".to_vec()))
        }

        fn open(&self, path: &Path) -> Option<io::Result<Box<dyn ContentRead>>> {
            self.read(path).map(|bytes| {
                bytes.map(|b| {
                    let reader: Box<dyn ContentRead> = Box::new(Cursor::new(b));
                    reader
                })
            })
        }

        fn version(&self, path: &Path) -> Option<u64> {
            self.kind(path).map(|_| 7)
        }

        fn ready(&self, path: &Path) -> Option<io::Result<()>> {
            self.read(path).map(|b| fs::write(path, b?))
        }
    }

    #[test]
    fn packed_and_plain_files_look_the_same() {
        let root = std::env::temp_dir().join(format!("hyp-content-{}", std::process::id()));
        let kit = root.join("Kit");
        fs::create_dir_all(kit.join("Sub")).unwrap();
        fs::write(kit.join("plain.wav"), b"12345").unwrap();
        let packed = kit.join("packed.wav");
        assert!(!is_file(&packed) && ready(&packed).is_ok() && !packed.exists());

        install(Some(Arc::new(One(root.clone()))));
        assert!(is_file(&packed) && exists(&packed) && is_dir(&kit));
        assert_eq!(file_len(&packed), Some(3));
        assert_eq!(packed_len(&packed), Some(3));
        assert_eq!(packed_len(&kit.join("plain.wav")), None);
        assert!(is_packed(&packed) && !is_packed(&kit.join("plain.wav")));
        assert_eq!(item(&packed).unwrap().modified, None);
        assert!(item(&kit.join("plain.wav")).unwrap().modified.is_some());
        assert!(item(&root.join("none")).is_none());
        assert_eq!(file_len(&kit.join("plain.wav")), Some(5));
        assert_eq!(file_len(&kit), None);
        assert_eq!(mark(&packed), Some((3, 7)));
        let plain = mark(&kit.join("plain.wav")).unwrap();
        assert!(plain.0 == 5 && plain.1 > 1_000_000_000_000);
        assert!(
            mark(&kit).is_none() && mark(&root).is_none() && mark(&root.join("none")).is_none()
        );
        let names = |items: Vec<Item>| items.iter().map(Item::name).collect::<Vec<_>>();
        assert_eq!(
            names(read_dir(&kit).unwrap()),
            ["Sub", "packed.wav", "plain.wav"]
        );
        assert!(read_dir(&root.join("none")).is_err());
        assert_eq!(read(&packed).unwrap(), b"abc");
        assert_eq!(read_to_string(&kit.join("plain.wav")).unwrap(), "12345");
        let mut text = String::new();
        open(&packed).unwrap().read_to_string(&mut text).unwrap();
        open(&kit.join("plain.wav"))
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "abc12345");
        assert_eq!(copy(&packed, &root.join("copy.wav")).unwrap(), 3);

        // Written on first use; the folder then still lists it once.
        ready(&packed).unwrap();
        assert!(packed.is_file());
        assert_eq!(read_dir(&kit).unwrap().len(), 3);
        install(None);
        assert!(source().is_none() && is_file(&packed));
        fs::remove_dir_all(&root).unwrap();
    }
}
