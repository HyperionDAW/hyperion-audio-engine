//! One source, several output files: the release-pack transcoder.
//!
//! The legacy release pack rendered a mix once and then streamed that file into every chosen
//! format (WAV 24, FLAC 24, MP3) in 16384-frame blocks, with a loudness meter and optional
//! per-block processing on the way, each output written to a hidden `.<name>.part` sibling and
//! moved into place only after the whole pass succeeded. [`transcode`] does the same with this
//! crate's decoders and encoders; the measurement and processing are the caller's callback.

use std::path::{Path, PathBuf};

use hyperion_core::{AudioBuffer, AudioViewMut};

use crate::{AudioDecoder, AudioEncoder, AudioFileError, EncoderConfig, EncoderOptions};

/// Frames per block, as in the legacy release pack.
pub const TRANSCODE_BLOCK_FRAMES: usize = 16_384;

/// One output file of a [`transcode`] pass.
#[derive(Debug, Clone)]
pub struct TranscodeTarget {
    /// Final path; written to a hidden `.<name>.part` sibling until the pass succeeds.
    pub path: PathBuf,
    /// Encoder configuration (format, rate, channels, encoding, dither, metadata).
    pub config: EncoderConfig,
    /// When `false`, failing to create this output skips it (reported in
    /// [`TranscodeReport::skipped`]) instead of failing the pass, like the legacy FLAC/MP3
    /// outputs. Write errors after creation always fail the pass.
    pub required: bool,
}

/// What a finished [`transcode`] pass produced.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TranscodeReport {
    /// Frames read from the source and written to every output.
    pub frames: u64,
    /// Files moved into place, in target order.
    pub written: Vec<PathBuf>,
    /// Optional targets that could not be created, with the reason.
    pub skipped: Vec<(PathBuf, String)>,
}

/// Outcome of the progress callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// Keep going.
    Continue,
    /// Stop; temporary files are removed and the pass returns `Ok(None)`.
    Cancel,
}

/// Hidden temporary sibling of `path` (`dir/.name.part`).
pub fn part_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map_or_else(|| "output".into(), |n| n.to_string_lossy().into_owned());
    path.with_file_name(format!(".{name}.part"))
}

/// `true` when both paths name one file; Windows and macOS do not tell upper from lower case.
fn same_file(a: &Path, b: &Path) -> bool {
    a == b
        || (cfg!(any(windows, target_os = "macos"))
            && a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase())
}

struct Open {
    target: usize,
    temp: PathBuf,
    channels: usize,
    encoder: Option<Box<dyn AudioEncoder>>,
}

fn remove_temps(open: &mut [Open]) {
    for o in open {
        // Close the writer before deleting its file (Windows keeps open files).
        o.encoder = None;
        let _ = std::fs::remove_file(&o.temp);
    }
}

/// Streams `source` into every target in [`TRANSCODE_BLOCK_FRAMES`]-frame blocks.
///
/// Each block carries the channels of the widest target, and at least every source channel (a
/// mono source is copied to every channel, as the legacy reader's "fill left and right" did;
/// missing source channels are silent). It is passed to `process(block, position)` for
/// metering or processing (so a mono target's fold-down sees both source channels), then
/// written to every output (an output with fewer channels takes the first ones). `progress`
/// receives the completed fraction after every block. On success every temporary file is moved
/// onto its final path. On a cancel, or an error up to that point, all temporary files are removed
/// and no final file is touched. If one of the moves itself fails, the remaining temporary files
/// are removed, the outputs moved before it stay in place and the error names the one that failed.
///
/// Returns `Ok(None)` when cancelled.
///
/// # Errors
/// Opening or decoding the source, creating a required output, writing or finishing any output,
/// or moving a finished file into place. `InvalidConfig`, before anything is written, if `targets`
/// is empty or names the same file twice.
pub fn transcode(
    source: &mut dyn AudioDecoder,
    targets: &[TranscodeTarget],
    opts: &EncoderOptions,
    mut process: impl FnMut(&mut AudioViewMut<'_>, u64),
    mut progress: impl FnMut(f64) -> Progress,
) -> Result<Option<TranscodeReport>, AudioFileError> {
    hyperion_rt::no_alloc::note_blocking_call();
    if targets.is_empty() {
        return Err(AudioFileError::InvalidConfig(
            "transcode needs at least one target".to_owned(),
        ));
    }
    // Two outputs on one path would share one temporary file and overwrite each other.
    for (i, t) in targets.iter().enumerate() {
        if targets[..i].iter().any(|o| same_file(&o.path, &t.path)) {
            return Err(AudioFileError::InvalidConfig(format!(
                "two outputs name the same file: {}",
                t.path.display()
            )));
        }
    }
    let mut report = TranscodeReport::default();
    let mut open: Vec<Open> = Vec::new();
    for (i, t) in targets.iter().enumerate() {
        let temp = part_path(&t.path);
        let _ = std::fs::remove_file(&temp);
        match crate::create_encoder(&temp, &t.config, opts) {
            Ok(encoder) => open.push(Open {
                target: i,
                temp,
                channels: usize::from(t.config.channels),
                encoder: Some(encoder),
            }),
            Err(e) => {
                let _ = std::fs::remove_file(&temp);
                if t.required {
                    remove_temps(&mut open);
                    return Err(e);
                }
                report.skipped.push((t.path.clone(), e.to_string()));
            }
        }
    }
    match run(source, &mut open, &mut process, &mut progress) {
        Ok(Some(frames)) => report.frames = frames,
        Ok(None) => {
            remove_temps(&mut open);
            return Ok(None);
        }
        Err(e) => {
            remove_temps(&mut open);
            return Err(e);
        }
    }
    // Finish every writer before moving anything, so a late failure leaves no partial set.
    let mut failure = None;
    for o in &mut open {
        if let Some(enc) = o.encoder.take()
            && let Err(e) = enc.finish()
        {
            failure = Some(e);
            break;
        }
    }
    if let Some(e) = failure {
        remove_temps(&mut open);
        return Err(e);
    }
    for o in &open {
        let dest = &targets[o.target].path;
        if let Err(e) = std::fs::rename(&o.temp, dest) {
            let msg = format!("{}: {e}", dest.display());
            remove_temps(&mut open);
            return Err(AudioFileError::Io(msg));
        }
        report.written.push(dest.clone());
    }
    Ok(Some(report))
}

/// Block loop. Returns the frame count, or `None` when cancelled.
fn run(
    source: &mut dyn AudioDecoder,
    open: &mut [Open],
    process: &mut impl FnMut(&mut AudioViewMut<'_>, u64),
    progress: &mut impl FnMut(f64) -> Progress,
) -> Result<Option<u64>, AudioFileError> {
    let src_channels = usize::from(source.info().channels).max(1);
    let total = source.info().frames;
    let out_channels = open
        .iter()
        .map(|o| o.channels)
        .max()
        .unwrap_or(src_channels);
    let mut decoded = AudioBuffer::new(src_channels, TRANSCODE_BLOCK_FRAMES);
    // Never narrower than the source: `process` folds a stereo source into a mono target's
    // first channel, so it must see the second one.
    let mut block = AudioBuffer::new(out_channels.max(src_channels), TRANSCODE_BLOCK_FRAMES);
    source.seek(0)?;
    let mut position = 0u64;
    loop {
        // Fill a whole block (decoders may return short reads before the end).
        let mut got = 0usize;
        while got < TRANSCODE_BLOCK_FRAMES {
            let mut view = decoded.view_mut();
            let mut part = view.slice_mut(got..TRANSCODE_BLOCK_FRAMES);
            let n = source.read(&mut part)?;
            if n == 0 {
                break;
            }
            got += n;
        }
        if got == 0 {
            break;
        }
        for ch in 0..block.num_channels() {
            let from = if src_channels == 1 { 0 } else { ch };
            let dst = &mut block.channel_mut(ch)[..got];
            if from < src_channels {
                dst.copy_from_slice(&decoded.channel(from)[..got]);
            } else {
                dst.fill(0.0);
            }
        }
        {
            let mut view = block.view_mut();
            let mut part = view.slice_mut(0..got);
            process(&mut part, position);
        }
        let view = block.view();
        let part = view.slice(0..got);
        for o in open.iter_mut() {
            if let Some(enc) = o.encoder.as_mut() {
                // Encoders read their own `config.channels` first channels of the block.
                enc.write(&part)?;
            }
        }
        position += got as u64;
        let fraction = total.map_or(0.0, |t| {
            if t == 0 {
                1.0
            } else {
                (position as f64 / t as f64).min(1.0)
            }
        });
        if progress(fraction) == Progress::Cancel {
            return Ok(None);
        }
        if got < TRANSCODE_BLOCK_FRAMES {
            break;
        }
    }
    Ok(Some(position))
}

#[cfg(test)]
mod tests;
