//! File identity checks for renders that read one file and replace another. Matches HyperION
//! 1.x behaviour: the master render refuses to overwrite its own source and notices when the
//! source changed under it.
//!
//! * [`same_file()`]: two paths name one file. Equal paths, or the same file identity (volume and
//!   file index on Windows, device and inode elsewhere), so hard links and different spellings of
//!   one path count as the same file.
//! * [`SourceWatch`]: a source file's size, modification time and identity, taken when a render
//!   starts. [`SourceWatch::unchanged`] is checked between passes and right before the output is
//!   committed, so a source replaced or edited during the render never yields an output.
//!
//! The legacy messages are [`MSG_SOURCE_GONE`], [`MSG_SOURCE_CHANGED`] and [`MSG_ALIASES`].

use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The source was missing or already different when the render started.
pub const MSG_SOURCE_GONE: &str = "The source audio is no longer available.";
/// The source changed while the render ran.
pub const MSG_SOURCE_CHANGED: &str =
    "The source audio changed during mastering; output was not replaced.";
/// The output became the source (a link or a rename) while the render ran.
pub const MSG_ALIASES: &str = "Output now aliases the source audio; neither file was replaced.";

/// `true` when `a` and `b` name the same existing file, or are equal paths.
#[must_use]
pub fn same_file(a: &Path, b: &Path) -> bool {
    if a.as_os_str().is_empty() || b.as_os_str().is_empty() {
        return false;
    }
    a == b || same_file::is_same_file(a, b).unwrap_or(false)
}

/// What a source file looked like when a render started.
#[derive(Debug)]
pub struct SourceWatch {
    path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
    identity: same_file::Handle,
}

impl SourceWatch {
    /// Notes `path` as it is now.
    ///
    /// # Errors
    /// [`MSG_SOURCE_GONE`] when the file cannot be read.
    pub fn new(path: &Path) -> Result<Self, &'static str> {
        // A packed source gets its plain file, which the handle below holds on to.
        hyperion_compat::content::ready(path).map_err(|_| MSG_SOURCE_GONE)?;
        let meta = std::fs::metadata(path).map_err(|_| MSG_SOURCE_GONE)?;
        if !meta.is_file() {
            return Err(MSG_SOURCE_GONE);
        }
        let identity = same_file::Handle::from_path(path).map_err(|_| MSG_SOURCE_GONE)?;
        Ok(Self {
            path: path.to_path_buf(),
            len: meta.len(),
            modified: meta.modified().ok(),
            identity,
        })
    }

    /// The watched path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `true` while the file at the path is still the same file with the same size and
    /// modification time.
    #[must_use]
    pub fn unchanged(&self) -> bool {
        let Ok(meta) = std::fs::metadata(&self.path) else {
            return false;
        };
        meta.is_file()
            && meta.len() == self.len
            && meta.modified().ok() == self.modified
            && same_file::Handle::from_path(&self.path).is_ok_and(|h| h == self.identity)
    }

    /// The legacy check before an output is committed: the source is unchanged and `output`
    /// is not the source.
    ///
    /// # Errors
    /// [`MSG_SOURCE_CHANGED`] or [`MSG_ALIASES`].
    pub fn check_before_commit(&self, output: &Path) -> Result<(), &'static str> {
        if !self.unchanged() {
            return Err(MSG_SOURCE_CHANGED);
        }
        if same_file(&self.path, output) {
            return Err(MSG_ALIASES);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
