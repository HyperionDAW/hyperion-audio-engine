//! Project audio conversion to a new sample rate ("Convert Audio" when the project rate changes).
//!
//! [`convert_files`] decodes each source, resamples it with the band-limited sinc resampler
//! ([`hyperion_dsp::resample::SincResampler`], [`SincQuality::HIGH`]), and writes the result
//! through [`crate::transcode`] (hidden `.part` file, atomic move). Sources are never written
//! to: an output that would land on a source path, or on any existing file, gets a numbered name
//! instead. Cancelling removes only this run's temporary file and keeps finished outputs, which
//! the report lists so the caller can relink or delete them.
//!
//! Deliberate differences from the HyperION 1.x conversion: readable
//! names (`Kick_48k.wav`) instead of `Processed-<uuid>.wav`, float instead of integer 32-bit WAV
//! by default, progress and cancel, and per-file failures reported instead of aborting the batch
//! ([`ConvertReport::discard_outputs`] restores the all-or-nothing behaviour). The caller picks
//! the folder (the legacy one was `Media/Converted Audio` next to the project).
//!
//! The project-side relink (swapping clip paths in one undo group) belongs to the project crate;
//! this module only returns the mapping old path -> new path.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use hyperion_core::{AudioBuffer, AudioViewMut};
use hyperion_dsp::resample::{SincQuality, SincResampler};

use crate::transcode::{Progress, TranscodeTarget, transcode};
use crate::{
    AudioDecoder, AudioFileError, AudioFileInfo, Dither, EncoderConfig, EncoderOptions, FileFormat,
    SampleEncoding,
};

/// Output format of a conversion. The default is 32-bit float WAV: the legacy conversion wrote
/// 32-bit WAV too, but as integers, which clips the resampler's overshoot above full scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConvertFormat {
    /// Same container and sample encoding as each source where this crate can write it (WAV,
    /// AIFF, FLAC as PCM); compressed or read-only sources are written as 24-bit WAV.
    KeepSource,
    /// Every output in this format and encoding.
    Encode {
        /// Container.
        format: FileFormat,
        /// Sample encoding.
        encoding: SampleEncoding,
    },
}

impl Default for ConvertFormat {
    fn default() -> Self {
        Self::Encode {
            format: FileFormat::Wav,
            encoding: SampleEncoding::Float { bits: 32 },
        }
    }
}

/// Where a run stands, passed to the progress callback.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConvertProgress {
    /// Index of the file being converted.
    pub file: usize,
    /// Number of files in the run.
    pub files: usize,
    /// Completed fraction of the whole run, `0.0..=1.0`.
    pub fraction: f64,
}

/// Result of a [`convert_files`] run.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ConvertReport {
    /// Converted files: (source, new file), in input order.
    pub converted: Vec<(PathBuf, PathBuf)>,
    /// Sources already at the target rate; nothing was written for them.
    pub unchanged: Vec<PathBuf>,
    /// Sources that could not be converted, with the reason; the run went on with the rest.
    pub failed: Vec<(PathBuf, String)>,
    /// `true` if the run was cancelled; files after the cancelled one were not touched.
    pub cancelled: bool,
}

impl ConvertReport {
    /// `true` if every source was converted or already at the rate (nothing failed, no cancel).
    pub fn is_complete(&self) -> bool {
        self.failed.is_empty() && !self.cancelled
    }

    /// Deletes the files this run wrote and clears [`converted`](Self::converted), for an
    /// all-or-nothing caller (the legacy conversion dropped the whole batch when one file
    /// failed). Sources are never touched. Returns the files that could not be deleted.
    pub fn discard_outputs(&mut self) -> Vec<(PathBuf, String)> {
        let mut errors = Vec::new();
        for (_, out) in self.converted.drain(..) {
            if let Err(e) = std::fs::remove_file(&out) {
                errors.push((out, e.to_string()));
            }
        }
        errors
    }
}

/// Converts `sources` to `target_rate` into `out_dir`.
///
/// Each output is named `<stem>_<rate>.<ext>` (for example `Kick_48k.wav`, `Pad_44.1k.flac`)
/// and numbered (`Kick_48k (2).wav`) when that name exists or is a source of this run, so
/// nothing is ever overwritten. Duplicate sources are converted once. A source that fails to
/// open, decode or write is listed in [`ConvertReport::failed`] and the run continues. The
/// `cancel` flag is checked between blocks; on cancel the current temporary file is removed and
/// the report (with `cancelled` set) lists what was finished.
///
/// # Errors
/// `InvalidConfig` for a zero target rate; `Io` if `out_dir` cannot be created. Per-file
/// problems are reported, not returned.
pub fn convert_files(
    sources: &[PathBuf],
    target_rate: u32,
    target_format: ConvertFormat,
    out_dir: &Path,
    mut progress: impl FnMut(ConvertProgress),
    cancel: &AtomicBool,
) -> Result<ConvertReport, AudioFileError> {
    hyperion_rt::no_alloc::note_blocking_call();
    if target_rate == 0 {
        return Err(AudioFileError::InvalidConfig(
            "target sample rate must be positive".to_owned(),
        ));
    }
    std::fs::create_dir_all(out_dir)
        .map_err(|e| AudioFileError::Io(format!("{}: {e}", out_dir.display())))?;
    let mut report = ConvertReport::default();
    let mut seen = HashSet::new();
    let unique: Vec<&PathBuf> = sources
        .iter()
        .filter(|p| seen.insert(identity(p)))
        .collect();
    // Never pick a source as an output name, even one later in the list.
    let mut reserved: HashSet<PathBuf> = unique.iter().map(|p| identity(p)).collect();
    let files = unique.len();
    for (i, src) in unique.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            break;
        }
        let base = i as f64 / files as f64;
        progress(ConvertProgress {
            file: i,
            files,
            fraction: base,
        });
        let outcome = convert_one(
            src,
            target_rate,
            target_format,
            out_dir,
            &mut reserved,
            &mut |f| {
                progress(ConvertProgress {
                    file: i,
                    files,
                    fraction: base + f / files as f64,
                });
            },
            cancel,
        );
        match outcome {
            Ok(One::Written(dest)) => report.converted.push(((*src).clone(), dest)),
            Ok(One::Unchanged) => report.unchanged.push((*src).clone()),
            Ok(One::Cancelled) => {
                report.cancelled = true;
                break;
            }
            Err(e) => report.failed.push(((*src).clone(), e.to_string())),
        }
    }
    if !report.cancelled {
        progress(ConvertProgress {
            file: files,
            files,
            fraction: 1.0,
        });
    }
    Ok(report)
}

enum One {
    Written(PathBuf),
    Unchanged,
    Cancelled,
}

fn convert_one(
    src: &Path,
    target_rate: u32,
    target_format: ConvertFormat,
    out_dir: &Path,
    reserved: &mut HashSet<PathBuf>,
    progress: &mut dyn FnMut(f64),
    cancel: &AtomicBool,
) -> Result<One, AudioFileError> {
    let mut dec = crate::open(src)?;
    let info = dec.info().clone();
    if info.sample_rate == target_rate {
        return Ok(One::Unchanged);
    }
    let (format, encoding) = output_format(&info, target_format);
    let dest = output_path(src, out_dir, target_rate, format, reserved);
    let mut metadata = info.metadata.clone();
    rescale_metadata(&mut metadata, info.sample_rate, target_rate);
    let config = EncoderConfig {
        format,
        sample_rate: target_rate,
        channels: info.channels,
        encoding,
        quality: None,
        dither: if matches!(encoding, SampleEncoding::Int { bits } if bits <= 16) {
            Dither::Tpdf
        } else {
            Dither::None
        },
        metadata,
    };
    let mut resampled = Resampled::new(dec.as_mut(), target_rate);
    let targets = [TranscodeTarget {
        path: dest.clone(),
        config,
        required: true,
    }];
    let done = transcode(
        &mut resampled,
        &targets,
        &EncoderOptions::default(),
        |_, _| {},
        |f| {
            progress(f);
            if cancel.load(Ordering::Relaxed) {
                Progress::Cancel
            } else {
                Progress::Continue
            }
        },
    );
    match done {
        Ok(Some(_)) => {
            reserved.insert(identity(&dest));
            Ok(One::Written(dest))
        }
        Ok(None) => Ok(One::Cancelled),
        Err(e) => Err(e),
    }
}

/// Container and encoding written for a source.
fn output_format(info: &AudioFileInfo, target: ConvertFormat) -> (FileFormat, SampleEncoding) {
    match target {
        ConvertFormat::Encode { format, encoding } => (format, encoding),
        ConvertFormat::KeepSource => match (info.format, info.encoding) {
            (
                f @ (FileFormat::Wav | FileFormat::Rf64 | FileFormat::Aiff | FileFormat::Flac),
                e @ (SampleEncoding::Int { .. } | SampleEncoding::Float { .. }),
            ) => {
                // FLAC stores integers only; AIFF here is integer PCM. A depth the encoder does not
                // write (8-bit WAV, 20-bit FLAC) goes to the next one it does.
                let e = match (f, e) {
                    (FileFormat::Flac | FileFormat::Aiff, SampleEncoding::Float { .. }) => {
                        SampleEncoding::Int { bits: 24 }
                    }
                    (_, SampleEncoding::Int { bits }) => {
                        let written: &[u16] = match f {
                            FileFormat::Flac => &[16, 24],
                            FileFormat::Aiff => &[8, 16, 24, 32],
                            _ => &[16, 24, 32],
                        };
                        let deepest = written[written.len() - 1];
                        SampleEncoding::Int {
                            bits: written
                                .iter()
                                .copied()
                                .find(|&w| w >= bits)
                                .unwrap_or(deepest),
                        }
                    }
                    _ => e,
                };
                (f, e)
            }
            _ => (FileFormat::Wav, SampleEncoding::Int { bits: 24 }),
        },
    }
}

fn extension(format: FileFormat) -> &'static str {
    match format {
        FileFormat::Wav | FileFormat::Rf64 => "wav",
        FileFormat::W64 => "w64",
        FileFormat::Aiff => "aif",
        FileFormat::Flac => "flac",
        FileFormat::Mp3 => "mp3",
        FileFormat::OggVorbis => "ogg",
        FileFormat::Opus => "opus",
        FileFormat::Aac => "m4a",
    }
}

/// `48000` -> `48k`, `44100` -> `44.1k`, `22050` -> `22.05k`, `11025` -> `11.025k`.
pub fn rate_label(rate: u32) -> String {
    let khz = format!("{:.3}", f64::from(rate) / 1000.0);
    let khz = khz.trim_end_matches('0').trim_end_matches('.');
    format!("{khz}k")
}

/// Path used to compare files (canonical when the file exists).
fn identity(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// `<out_dir>/<stem>_<rate>.<ext>`, numbered while it exists or is reserved.
fn output_path(
    src: &Path,
    out_dir: &Path,
    rate: u32,
    format: FileFormat,
    reserved: &HashSet<PathBuf>,
) -> PathBuf {
    let stem = src
        .file_stem()
        .map_or_else(|| "audio".into(), |s| s.to_string_lossy().into_owned());
    let ext = extension(format);
    let label = rate_label(rate);
    let mut n = 1u32;
    loop {
        let name = if n == 1 {
            format!("{stem}_{label}.{ext}")
        } else {
            format!("{stem}_{label} ({n}).{ext}")
        };
        let path = out_dir.join(name);
        if !path.exists() && !reserved.contains(&identity(&path)) {
            return path;
        }
        n += 1;
    }
}

/// Moves loop and cue positions to the new rate.
fn rescale_metadata(m: &mut crate::Metadata, from: u32, to: u32) {
    let scale = |f: u64| -> u64 {
        u64::try_from(u128::from(f) * u128::from(to) / u128::from(from.max(1))).unwrap_or(u64::MAX)
    };
    for l in &mut m.loops {
        l.start = scale(l.start);
        l.end = scale(l.end);
    }
    for c in &mut m.cues {
        c.frame = scale(c.frame);
    }
    m.bwf_time_reference = m.bwf_time_reference.map(scale);
}

/// Input frames pulled from the source per refill.
const BLOCK: usize = 4096;

/// A decoder that resamples another decoder's output to `rate` (sequential reads; seeking only
/// back to the start).
struct Resampled<'a> {
    inner: &'a mut dyn AudioDecoder,
    info: AudioFileInfo,
    from: u32,
    step: f64,
    resamplers: Vec<SincResampler>,
    input: AudioBuffer,
    /// Output of channels the caller's buffer has no room for.
    scratch: Vec<f32>,
    in_len: usize,
    in_off: usize,
    src_frames: u64,
    src_eof: bool,
    flush_left: usize,
    pos: u64,
    /// Output length: `ceil(source frames * to / from)`, known up front or at the source end.
    limit: Option<u64>,
}

fn out_len(frames: u64, from: u32, to: u32) -> u64 {
    let num = u128::from(frames) * u128::from(to);
    u64::try_from(num.div_ceil(u128::from(from.max(1)))).unwrap_or(u64::MAX)
}

impl<'a> Resampled<'a> {
    fn new(inner: &'a mut dyn AudioDecoder, rate: u32) -> Self {
        let src = inner.info().clone();
        let from = src.sample_rate.max(1);
        let step = f64::from(from) / f64::from(rate.max(1));
        let channels = usize::from(src.channels).max(1);
        let resamplers = (0..channels)
            .map(|_| SincResampler::new(SincQuality::HIGH, step.max(1.0)))
            .collect();
        let limit = src.frames.map(|f| out_len(f, from, rate));
        let mut info = src;
        info.sample_rate = rate;
        info.frames = limit;
        Self {
            inner,
            info,
            from,
            step,
            resamplers,
            input: AudioBuffer::new(channels, BLOCK),
            scratch: Vec::new(),
            in_len: 0,
            in_off: 0,
            src_frames: 0,
            src_eof: false,
            flush_left: 0,
            pos: 0,
            limit,
        }
    }

    fn restart(&mut self) -> Result<(), AudioFileError> {
        self.inner.seek(0)?;
        for r in &mut self.resamplers {
            r.reset();
        }
        self.in_len = 0;
        self.in_off = 0;
        self.src_frames = 0;
        self.src_eof = false;
        self.flush_left = 0;
        self.pos = 0;
        Ok(())
    }

    /// Refills the input block; `false` when nothing is left (source and flush done).
    fn refill(&mut self) -> Result<bool, AudioFileError> {
        if !self.src_eof {
            let n = self.inner.read(&mut self.input.view_mut())?;
            if n > 0 {
                self.src_frames += n as u64;
                self.in_len = n;
                self.in_off = 0;
                return Ok(true);
            }
            self.src_eof = true;
            self.limit = Some(out_len(self.src_frames, self.from, self.info.sample_rate));
            // Zeros past the end let the last outputs see their whole kernel.
            self.flush_left = self.resamplers[0].lookahead(self.step)
                + usize::try_from(self.from.div_ceil(self.info.sample_rate.max(1))).unwrap_or(64)
                + 4;
        }
        if self.flush_left == 0 {
            return Ok(false);
        }
        let n = self.flush_left.min(BLOCK);
        for ch in 0..self.input.num_channels() {
            self.input.channel_mut(ch)[..n].fill(0.0);
        }
        self.flush_left -= n;
        self.in_len = n;
        self.in_off = 0;
        Ok(true)
    }
}

impl AudioDecoder for Resampled<'_> {
    fn info(&self) -> &AudioFileInfo {
        &self.info
    }

    fn channel_order(&self) -> crate::ChannelOrder {
        self.inner.channel_order()
    }

    fn seek(&mut self, frame: u64) -> Result<(), AudioFileError> {
        if frame == self.pos {
            Ok(())
        } else if frame == 0 {
            self.restart()
        } else {
            Err(AudioFileError::InvalidConfig(
                "resampled stream seeks only to the start".to_owned(),
            ))
        }
    }

    fn read(&mut self, out: &mut AudioViewMut<'_>) -> Result<usize, AudioFileError> {
        let want = out.frames();
        let channels = self.input.num_channels();
        let mut done = 0usize;
        while done < want {
            let room = match self.limit {
                Some(l) if self.pos >= l => break,
                Some(l) => {
                    usize::try_from(l - self.pos).map_or(want - done, |r| r.min(want - done))
                }
                None => want - done,
            };
            // Run the resamplers even on an empty input slice: they may still hold enough
            // buffered input for more output (a small read can stop them before they drain).
            let mut step_result = (0, 0);
            for ch in 0..channels.min(out.num_channels()) {
                let input = &self.input.channel(ch)[self.in_off..self.in_len];
                let output = &mut out.channel_mut(ch)[done..done + room];
                step_result = self.resamplers[ch].process(input, output, self.step);
            }
            if out.num_channels() < channels {
                // Keep channels the caller does not read in step with the others.
                self.scratch.resize(room, 0.0);
                for ch in out.num_channels()..channels {
                    let input = &self.input.channel(ch)[self.in_off..self.in_len];
                    step_result = self.resamplers[ch].process(input, &mut self.scratch, self.step);
                }
            }
            let (consumed, produced) = step_result;
            for ch in channels..out.num_channels() {
                out.channel_mut(ch)[done..done + produced].fill(0.0);
            }
            self.in_off += consumed;
            done += produced;
            self.pos += produced as u64;
            if produced == 0 && self.in_off == self.in_len && !self.refill()? {
                break;
            }
        }
        Ok(done)
    }
}

#[cfg(test)]
mod tests;
