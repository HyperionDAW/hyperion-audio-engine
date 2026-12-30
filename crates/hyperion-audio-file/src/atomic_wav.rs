//! Transactional 24-bit WAV output of the mastering export.
//!
//! [`AtomicWavWriter`] streams blocks into a hidden temporary file next to the target and only
//! [`AtomicWavWriter::finish`] puts it in place: it finalises the WAV, syncs it to disk,
//! re-opens it to check length, channels, rate and bit depth, and renames it over the target.
//! Dropping the writer without `finish` (cancel) or any error removes the temporary file, so an
//! existing target is never touched by a failed or cancelled run. Samples that are not finite
//! are refused, like the legacy "invalid samples" check. 24-bit integer PCM without dither and
//! without metadata, as the legacy writer.

use std::fs::{File, OpenOptions};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use hyperion_core::AudioView;

use crate::{
    AudioEncoder, AudioFileError, Dither, EncoderConfig, FileFormat, Metadata, SampleEncoding,
    WavEncoder,
};

/// Bit depth of the output.
pub const ATOMIC_WAV_BITS: u16 = 24;

/// Distinguishes temporary files of writers running at the same time in one process.
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

fn io_err(what: &str, e: &std::io::Error) -> AudioFileError {
    AudioFileError::Io(format!("{what}: {e}"))
}

/// Hidden temporary path beside `target`: `.<name>.<pid>-<n>.part`.
fn temp_path(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .map_or_else(|| "output".into(), |n| n.to_string_lossy().into_owned());
    let n = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    target.with_file_name(format!(".{name}.{}-{n}.part", std::process::id()))
}

/// Streams a 24-bit WAV into a temporary file and replaces the target only on
/// [`finish`](Self::finish). See the module docs.
#[derive(Debug)]
pub struct AtomicWavWriter {
    target: PathBuf,
    temp: PathBuf,
    encoder: Option<WavEncoder<BufWriter<File>>>,
    sample_rate: u32,
    channels: u16,
    frames: u64,
}

impl AtomicWavWriter {
    /// Starts a run for `target` (`sample_rate` Hz, 1 or 2 channels). Creates the target's
    /// folder when missing; the target itself is not touched until `finish`.
    ///
    /// # Errors
    /// [`AudioFileError::InvalidConfig`] for a bad format or a target that is a folder,
    /// [`AudioFileError::Io`] when the folder or the temporary file cannot be created.
    pub fn create(target: &Path, sample_rate: u32, channels: u16) -> Result<Self, AudioFileError> {
        hyperion_rt::no_alloc::note_blocking_call();
        if sample_rate == 0 || !(1..=2).contains(&channels) {
            return Err(AudioFileError::InvalidConfig(
                "Invalid mastered audio format; output was not replaced.".into(),
            ));
        }
        if target.is_dir() || target.file_name().is_none() {
            return Err(AudioFileError::InvalidConfig(
                "The mastered output must be a file, not a folder.".into(),
            ));
        }
        if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| io_err("Could not create the mastered output directory", &e))?;
        }
        let temp = temp_path(target);
        let cfg = EncoderConfig {
            format: FileFormat::Wav,
            sample_rate,
            channels,
            encoding: SampleEncoding::Int {
                bits: ATOMIC_WAV_BITS,
            },
            quality: None,
            dither: Dither::None,
            metadata: Metadata::default(),
        };
        let encoder = match WavEncoder::create(&temp, &cfg) {
            Ok(e) => e,
            Err(e) => {
                let _ = std::fs::remove_file(&temp);
                return Err(e);
            }
        };
        Ok(Self {
            target: target.to_path_buf(),
            temp,
            encoder: Some(encoder),
            sample_rate,
            channels,
            frames: 0,
        })
    }

    /// The temporary file being written.
    #[must_use]
    pub fn temp_path(&self) -> &Path {
        &self.temp
    }

    /// Frames written so far.
    #[must_use]
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Appends a block (planar; missing channels are written as silence, extra ones ignored).
    ///
    /// # Errors
    /// [`AudioFileError::InvalidConfig`] when the block holds a sample that is not finite,
    /// [`AudioFileError::Io`] on a write failure. After an error the run cannot be finished;
    /// drop the writer (the temporary file is removed).
    pub fn write(&mut self, block: &AudioView<'_>) -> Result<(), AudioFileError> {
        let Some(enc) = self.encoder.as_mut() else {
            return Err(AudioFileError::InvalidConfig(
                "Writing the temporary mastered WAV failed; the previous output was retained."
                    .into(),
            ));
        };
        let channels = usize::from(self.channels).min(block.num_channels());
        if (0..channels).any(|ch| block.channel(ch).iter().any(|s| !s.is_finite())) {
            self.encoder = None;
            return Err(AudioFileError::InvalidConfig(
                "Mastered audio contains invalid samples; output was not replaced.".into(),
            ));
        }
        if let Err(e) = enc.write(block) {
            self.encoder = None;
            return Err(e);
        }
        self.frames += block.frames() as u64;
        Ok(())
    }

    /// Finalises and syncs the temporary WAV, checks it and renames it over the target
    /// (replacing an existing file). Returns the frames written.
    ///
    /// # Errors
    /// [`AudioFileError::Io`] / [`AudioFileError::Corrupt`] when finalising, syncing, the check
    /// or the rename fails; the temporary file is then removed and the target is unchanged.
    pub fn finish(self) -> Result<u64, AudioFileError> {
        self.finish_checked(|| Ok(()))
    }

    /// [`Self::finish`] that runs `check` after the temporary WAV is verified and right before
    /// it replaces the target; an `Err` from `check` keeps the target unchanged (the legacy
    /// source-changed and aliasing checks, [`crate::file_guard::SourceWatch`]).
    ///
    /// # Errors
    /// As [`Self::finish`], and [`AudioFileError::InvalidConfig`] with `check`'s message.
    pub fn finish_checked(
        mut self,
        check: impl FnOnce() -> Result<(), String>,
    ) -> Result<u64, AudioFileError> {
        hyperion_rt::no_alloc::note_blocking_call();
        let enc = self.encoder.take().ok_or_else(|| {
            AudioFileError::InvalidConfig(
                "Writing the temporary mastered WAV failed; the previous output was retained."
                    .into(),
            )
        })?;
        Box::new(enc).finish()?;
        OpenOptions::new()
            .write(true)
            .open(&self.temp)
            .and_then(|f| f.sync_all())
            .map_err(|e| io_err("Could not flush the temporary mastered WAV", &e))?;
        self.verify()?;
        check().map_err(AudioFileError::InvalidConfig)?;
        std::fs::rename(&self.temp, &self.target).map_err(|e| {
            io_err(
                "Could not commit the mastered WAV; the previous output was retained",
                &e,
            )
        })?;
        Ok(self.frames)
    }

    fn verify(&self) -> Result<(), AudioFileError> {
        let bad = || {
            AudioFileError::Corrupt(
                "Temporary mastered WAV verification failed; the previous output was retained."
                    .into(),
            )
        };
        let decoder = crate::open(&self.temp).map_err(|_| bad())?;
        let info = decoder.info();
        let ok = info.sample_rate == self.sample_rate
            && info.channels == self.channels
            && info.frames == Some(self.frames)
            && info.encoding
                == (SampleEncoding::Int {
                    bits: ATOMIC_WAV_BITS,
                });
        if ok { Ok(()) } else { Err(bad()) }
    }
}

impl Drop for AtomicWavWriter {
    fn drop(&mut self) {
        // After a successful rename the temporary path no longer exists; otherwise this is a
        // cancel or a failure and the partial file goes away.
        self.encoder = None;
        if self.temp.exists() {
            let _ = std::fs::remove_file(&self.temp);
        }
    }
}

#[cfg(test)]
mod tests {
    use hyperion_core::AudioBuffer;

    use super::*;

    struct Dir(PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn dir(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("hyp_atomic_wav_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    fn block(frames: usize, value: f32) -> AudioBuffer {
        let mut b = AudioBuffer::new(2, frames);
        for ch in 0..2 {
            b.channel_mut(ch).fill(value);
        }
        b
    }

    fn entries(d: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn finish_replaces_the_target_with_a_checked_24_bit_wav() {
        let d = dir("ok");
        let target = d.0.join("sub").join("master.wav");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"old").unwrap();
        let mut w = AtomicWavWriter::create(&target, 48_000, 2).unwrap();
        let temp = w.temp_path().to_path_buf();
        assert!(temp.exists());
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"old",
            "target untouched while writing"
        );
        for _ in 0..3 {
            w.write(&block(5000, 0.5).view()).unwrap();
        }
        assert_eq!(w.finish().unwrap(), 15_000);
        assert!(!temp.exists());
        let mut dec = crate::open(&target).unwrap();
        let info = dec.info().clone();
        assert_eq!(info.frames, Some(15_000));
        assert_eq!(info.encoding, SampleEncoding::Int { bits: 24 });
        let mut out = AudioBuffer::new(2, 16);
        dec.read(&mut out.view_mut()).unwrap();
        assert!((out.channel(1)[3] - 0.5).abs() < 1e-6);
        assert_eq!(entries(target.parent().unwrap()), vec!["master.wav"]);
    }

    #[test]
    fn a_failed_commit_check_keeps_the_old_target() {
        let d = dir("check");
        let target = d.0.join("master.wav");
        std::fs::write(&target, b"old").unwrap();
        let mut w = AtomicWavWriter::create(&target, 48_000, 2).unwrap();
        w.write(&block(2000, 0.25).view()).unwrap();
        let err = w
            .finish_checked(|| Err(crate::file_guard::MSG_SOURCE_CHANGED.to_owned()))
            .unwrap_err();
        assert_eq!(
            err,
            AudioFileError::InvalidConfig(crate::file_guard::MSG_SOURCE_CHANGED.to_owned())
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert_eq!(entries(&d.0), vec!["master.wav"], "temporary file removed");
        // A passing check commits.
        let mut w = AtomicWavWriter::create(&target, 48_000, 2).unwrap();
        w.write(&block(2000, 0.25).view()).unwrap();
        assert_eq!(w.finish_checked(|| Ok(())).unwrap(), 2000);
        assert_ne!(std::fs::read(&target).unwrap(), b"old");
    }

    #[test]
    fn dropping_without_finish_cancels_and_keeps_the_old_target() {
        let d = dir("cancel");
        let target = d.0.join("master.wav");
        std::fs::write(&target, b"old").unwrap();
        let mut w = AtomicWavWriter::create(&target, 44_100, 1).unwrap();
        w.write(&block(1000, 0.1).view()).unwrap();
        drop(w);
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert_eq!(entries(&d.0), vec!["master.wav"]);
        // A new target is not created at all by a cancelled run.
        let fresh = d.0.join("new.wav");
        drop(AtomicWavWriter::create(&fresh, 44_100, 2).unwrap());
        assert!(!fresh.exists());
        assert_eq!(entries(&d.0), vec!["master.wav"]);
    }

    #[test]
    fn a_write_error_leaves_the_target_and_removes_the_temporary_file() {
        let d = dir("error");
        let target = d.0.join("master.wav");
        std::fs::write(&target, b"old").unwrap();
        let mut w = AtomicWavWriter::create(&target, 48_000, 2).unwrap();
        w.write(&block(100, 0.2).view()).unwrap();
        let mut bad = block(100, 0.2);
        bad.channel_mut(1)[50] = f32::NAN;
        let err = w.write(&bad.view()).unwrap_err();
        assert!(matches!(err, AudioFileError::InvalidConfig(m) if m.contains("invalid samples")));
        assert!(w.write(&block(10, 0.0).view()).is_err(), "the run is over");
        assert!(w.finish().is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert_eq!(entries(&d.0), vec!["master.wav"]);
    }

    #[test]
    fn bad_formats_and_folder_targets_are_refused() {
        let d = dir("refuse");
        assert!(AtomicWavWriter::create(&d.0.join("a.wav"), 48_000, 3).is_err());
        assert!(AtomicWavWriter::create(&d.0.join("a.wav"), 0, 2).is_err());
        assert!(AtomicWavWriter::create(&d.0, 48_000, 2).is_err());
        assert!(entries(&d.0).is_empty());
    }
}
