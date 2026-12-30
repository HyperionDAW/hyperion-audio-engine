//! Decoding through the FFmpeg program: the fallback for what the built-in decoders cannot read
//! where the OS has no codec the program can use (AAC, HE-AAC with SBR/PS, WMA
//! and the other formats only FFmpeg knows, on Linux; on Windows and macOS what their own codecs
//! do not take, as on Windows N, which has none).
//!
//! FFmpeg runs as a separate program and is never linked (found by [`crate::ffmpeg_tools`]). On
//! import the file is decoded once into
//! a 32-bit float WAV in a cache folder (RF64 past 4 GiB) and then read with the native WAV
//! reader, so length and seeking are exact. The cache file is named after the source and keyed
//! on its path, size and modification time, so a changed source is decoded again. An MP4 file
//! with gapless data (iTunSMPB or an edit list) is cached untrimmed and served without its
//! encoder delay and end padding, from the container's numbers, the same trim as the Media
//! Foundation decoder, whatever FFmpeg version runs. AAC-LC, which the OS decodes packet by packet
//! elsewhere, is cached untrimmed too and served as the container describes it, encoder delay
//! included, so a clip plays the same frames on every system. The cache is
//! kept below [`DEFAULT_CACHE_LIMIT`] bytes (oldest decodes go first; one still open elsewhere is
//! skipped where the OS refuses to delete it).
//!
//! When FFmpeg is missing, a file that looks like one of these formats fails with
//! [`NEEDS_FFMPEG_MESSAGE`] instead of the built-in decoder's reason.

use std::collections::hash_map::DefaultHasher;
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use hyperion_core::AudioViewMut;

use crate::ffmpeg_tools::{self, ToolsError};
use crate::wav::WavDecoder;
use crate::{AudioDecoder, AudioFileError, AudioFileInfo, FileFormat};

/// Shown when a file needs FFmpeg and FFmpeg cannot be found.
pub const NEEDS_FFMPEG_MESSAGE: &str = ffmpeg_tools::MISSING_MESSAGE;

/// Cache size kept by default (bytes).
pub const DEFAULT_CACHE_LIMIT: u64 = 4 << 30;

/// The folder below the system temporary folder used when no cache folder is set.
pub const DEFAULT_CACHE_FOLDER: &str = "hyperion-decoded";

/// Where [`crate::open`] finds FFmpeg and keeps its decodes. The application sets it from
/// Settings with [`configure`]; unset fields use the FFmpeg found by [`crate::ffmpeg_tools`] and
/// the
/// system temporary folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FfmpegDecodeSetup {
    /// The FFmpeg location chosen in Settings (a folder or the `ffmpeg` executable).
    pub ffmpeg: Option<PathBuf>,
    /// The cache folder.
    pub cache_dir: Option<PathBuf>,
    /// The cache size limit in bytes; `None` is [`DEFAULT_CACHE_LIMIT`].
    pub cache_limit: Option<u64>,
}

static SETUP: Mutex<FfmpegDecodeSetup> = Mutex::new(FfmpegDecodeSetup {
    ffmpeg: None,
    cache_dir: None,
    cache_limit: None,
});

/// Sets where [`crate::open`] finds FFmpeg and keeps its decodes.
pub fn configure(setup: FfmpegDecodeSetup) {
    *SETUP
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = setup;
}

/// The current setup.
#[must_use]
pub fn setup() -> FfmpegDecodeSetup {
    SETUP
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// A file decoded by FFmpeg, read back from its cached WAV. Labelled [`FileFormat::Aac`] like the
/// Media Foundation fallback (the contract has no WMA variant).
pub struct FfmpegDecoder {
    info: AudioFileInfo,
    inner: WavDecoder<BufReader<File>>,
    cached: PathBuf,
    /// First frame of the cached decode that belongs to the source (the MP4 encoder delay).
    first: u64,
    /// Source frames: the cached decode without the MP4 encoder delay and end padding.
    frames: u64,
    /// Read position in source frames.
    pos: u64,
}

impl std::fmt::Debug for FfmpegDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FfmpegDecoder")
            .field("info", &self.info)
            .field("cached", &self.cached)
            .finish_non_exhaustive()
    }
}

impl FfmpegDecoder {
    /// Decodes the first audio stream of `path` with the program `ffmpeg` into `cache_dir` (or
    /// reuses an earlier decode of the same, unchanged file) and opens the result.
    ///
    /// # Errors
    /// `Io` when the source or the cache folder cannot be used, `UnsupportedFormat` when FFmpeg
    /// cannot be started or cannot decode the file.
    pub fn open(path: &Path, ffmpeg: &Path, cache_dir: &Path) -> Result<Self, AudioFileError> {
        hyperion_rt::no_alloc::note_blocking_call();
        // An MP4 file that declares its encoder delay and padding (iTunSMPB or an edit list) is
        // decoded untrimmed and trimmed here, from the container's numbers. FFmpeg's own trim
        // differs between versions: 8.x (libavformat 62) dropped only the delay counted at the
        // AAC core rate from an HE-AAC file and kept the end padding, 4852 frames too many for
        // `tests/data/he_aac_tone.m4a`; 9.x trims all of it.
        let gapless = crate::sym::is_mp4_family(path)
            .then(|| crate::sym::mp4_gapless(path))
            .flatten();
        let cached = cache_dir.join(cache_name(path)?);
        if let Ok(dec) = Self::from_cache(&cached, gapless) {
            return Ok(dec);
        }
        decode_to(&cached, path, |part| {
            ffmpeg_command(ffmpeg, path, part, gapless.is_some())
        })?;
        Self::from_cache(&cached, gapless)
    }

    /// Like [`Self::open`] for an AAC-LC file that `described` was read from: every decoded frame
    /// from the first packet on, encoder delay included, with the length, rate, channels and tags
    /// of `described`. These are the frames the packet decoders (`aac`) give.
    ///
    /// # Errors
    /// See [`Self::open`].
    #[cfg(any(test, not(feature = "aac")))]
    pub(crate) fn open_described(
        path: &Path,
        ffmpeg: &Path,
        cache_dir: &Path,
        described: AudioFileInfo,
    ) -> Result<Self, AudioFileError> {
        hyperion_rt::no_alloc::note_blocking_call();
        let cached = cache_dir.join(cache_name_for(path, CACHE_LAYOUT_DESCRIBED)?);
        let mut dec = match Self::from_cache(&cached, None) {
            Ok(dec) => dec,
            Err(_) => {
                decode_to(&cached, path, |part| {
                    described_command(ffmpeg, path, part, &described)
                })?;
                Self::from_cache(&cached, None)?
            }
        };
        if let Some(frames) = described.frames {
            dec.frames = dec.frames.min(frames);
        }
        dec.info = AudioFileInfo {
            frames: described.frames.or(dec.info.frames),
            ..described
        };
        Ok(dec)
    }

    /// Opens a cached decode; with `gapless`, the decode is untrimmed and only the source span
    /// of it is served.
    fn from_cache(
        cached: &Path,
        gapless: Option<crate::sym::Mp4Gapless>,
    ) -> Result<Self, AudioFileError> {
        let file = File::open(cached)
            .map_err(|e| AudioFileError::Io(format!("{}: {e}", cached.display())))?;
        let mut inner = WavDecoder::new(BufReader::new(file))?;
        let mut info = inner.info().clone();
        info.format = FileFormat::Aac;
        let total = info.frames.unwrap_or(0);
        let (first, frames) =
            gapless.map_or((0, total), |g| g.source_span(total, info.sample_rate));
        if first > 0 {
            inner.seek(first)?;
        }
        info.frames = Some(frames);
        Ok(Self {
            info,
            inner,
            cached: cached.to_path_buf(),
            first,
            frames,
            pos: 0,
        })
    }

    /// The cached decode this reads.
    #[must_use]
    pub fn cached_path(&self) -> &Path {
        &self.cached
    }
}

impl AudioDecoder for FfmpegDecoder {
    fn info(&self) -> &AudioFileInfo {
        &self.info
    }

    fn seek(&mut self, frame: u64) -> Result<(), AudioFileError> {
        let frame = frame.min(self.frames);
        self.inner.seek(self.first + frame)?;
        self.pos = frame;
        Ok(())
    }

    fn read(&mut self, out: &mut AudioViewMut<'_>) -> Result<usize, AudioFileError> {
        let left = usize::try_from(self.frames - self.pos).unwrap_or(usize::MAX);
        let want = out.frames().min(left);
        if want == 0 {
            return Ok(0);
        }
        let n = self.inner.read(&mut out.slice_mut(0..want))?;
        self.pos += n as u64;
        Ok(n)
    }
}

/// `<stem>-<key>.wav`: the source name for people looking in the folder, the key for identity.
fn cache_name(path: &Path) -> Result<String, AudioFileError> {
    cache_name_for(path, CACHE_LAYOUT)
}

fn cache_name_for(path: &Path, layout: u32) -> Result<String, AudioFileError> {
    let meta = std::fs::metadata(path)
        .map_err(|e| AudioFileError::Io(format!("{}: {e}", path.display())))?;
    let mut h = DefaultHasher::new();
    layout.hash(&mut h);
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .hash(&mut h);
    meta.len().hash(&mut h);
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .hash(&mut h);
    let stem: String = path
        .file_stem()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    Ok(format!("{stem}-{:016x}.wav", h.finish()))
}

/// What the cached decodes hold; part of every cache name, so a decode written under another
/// layout is never read back. 2: MP4 files with gapless data are cached untrimmed (the trim is
/// applied on reading); layout 1 held FFmpeg's own, version-dependent trim.
const CACHE_LAYOUT: u32 = 2;

/// The layout of [`FfmpegDecoder::open_described`]: all frames from the first packet on.
#[cfg(any(test, not(feature = "aac")))]
const CACHE_LAYOUT_DESCRIBED: u32 = 3;

/// A temporary name next to `cached`, unique within and across processes.
fn part_name(cached: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let name = cached
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    cached.with_file_name(format!(".{name}.{}.{n}.part", std::process::id()))
}

/// The FFmpeg command line: the first audio stream of `input`, as 32-bit float WAV, to `output`.
/// Both paths go through the `file:` protocol so a name is never read as an option or a URL.
/// `untrimmed`: keep the encoder delay and padding (no edit list, decoder skip info not applied);
/// [`FfmpegDecoder`] trims them from the container's own numbers.
fn ffmpeg_command(ffmpeg: &Path, input: &Path, output: &Path, untrimmed: bool) -> Command {
    let input_options: &[&str] = if untrimmed {
        &["-flags2", "+skip_manual", "-ignore_editlist", "1"]
    } else {
        &[]
    };
    command(ffmpeg, input_options, input, &[], output)
}

/// The command for [`FfmpegDecoder::open_described`]: untrimmed, at the described rate and channel
/// count (FFmpeg decodes unannounced SBR at twice the rate the container gives).
#[cfg(any(test, not(feature = "aac")))]
fn described_command(
    ffmpeg: &Path,
    input: &Path,
    output: &Path,
    described: &AudioFileInfo,
) -> Command {
    let mut input_options = vec!["-flags2", "+skip_manual"];
    // The option belongs to the MP4 reader; the others refuse it.
    if head(input).get(4..8) == Some(b"ftyp".as_slice()) {
        input_options.extend(["-ignore_editlist", "1"]);
    }
    let rate = described.sample_rate.to_string();
    let channels = described.channels.to_string();
    command(
        ffmpeg,
        &input_options,
        input,
        &["-ar", &rate, "-ac", &channels],
        output,
    )
}

fn command(
    ffmpeg: &Path,
    input_options: &[&str],
    input: &Path,
    output_options: &[&str],
    output: &Path,
) -> Command {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y"])
        .args(input_options)
        .arg("-i")
        .arg(file_url(input))
        .args(["-map", "0:a:0", "-vn", "-sn", "-dn"])
        .args(output_options)
        .args(["-c:a", "pcm_f32le", "-rf64", "auto", "-f", "wav"])
        .arg(file_url(output))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    crate::mp3::no_console_window(&mut cmd);
    cmd
}

pub(crate) fn file_url(path: &Path) -> std::ffi::OsString {
    let mut s = std::ffi::OsString::from("file:");
    s.push(path.as_os_str());
    s
}

/// Runs the command `build` makes for a temporary file and puts the finished decode at `cached`.
/// Nothing is left behind when it fails.
fn decode_to(
    cached: &Path,
    input: &Path,
    build: impl FnOnce(&Path) -> Command,
) -> Result<(), AudioFileError> {
    if let Some(dir) = cached.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| AudioFileError::Io(format!("{}: {e}", dir.display())))?;
    }
    let part = part_name(cached);
    let result = run_ffmpeg(build(&part), input).and_then(|()| {
        std::fs::rename(&part, cached)
            .map_err(|e| AudioFileError::Io(format!("{}: {e}", cached.display())))
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

fn run_ffmpeg(mut command: Command, input: &Path) -> Result<(), AudioFileError> {
    let out = command.output().map_err(|e| {
        AudioFileError::UnsupportedFormat(format!(
            "cannot start {}: {e}",
            command.get_program().display()
        ))
    })?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let why = stderr
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("no message");
    Err(AudioFileError::UnsupportedFormat(format!(
        "FFmpeg could not decode {} ({}): {why}",
        input.display(),
        out.status
    )))
}

/// Whether `name` is one this cache gives its decodes: `<source name>-<16 hex digits>.wav`.
fn is_cache_name(name: &str) -> bool {
    let Some((stem, key)) = name.strip_suffix(".wav").and_then(|n| n.rsplit_once('-')) else {
        return false;
    };
    !stem.is_empty()
        && key.len() == 16
        && key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Deletes the oldest decodes in `dir` until the decodes there fit in `limit` bytes; `keep` is
/// never deleted. Only files with a cache name count and are deleted: anything else in the
/// folder, `.wav` files included, is not ours. Files the OS will not delete (open elsewhere on
/// Windows) are skipped. Returns how many files were deleted.
pub fn prune_cache(dir: &Path, limit: u64, keep: Option<&Path>) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = rd
        .filter_map(Result::ok)
        .filter_map(|e| {
            let path = e.path();
            let ours = e.file_name().to_str().is_some_and(is_cache_name);
            let meta = e.metadata().ok()?;
            (ours && meta.is_file())
                .then(|| (meta.modified().unwrap_or(UNIX_EPOCH), meta.len(), path))
        })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    files.sort_by_key(|f| f.0);
    let mut deleted = 0;
    for (_, len, path) in files {
        if total <= limit {
            break;
        }
        if keep == Some(path.as_path()) {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            total -= len;
            deleted += 1;
        }
    }
    deleted
}

/// Whether the first bytes look like a format FFmpeg would decode and the built-in decoders may
/// not: MP4/M4A (`ftyp`), ASF/WMA, ADTS AAC, Matroska/WebM, CAF.
#[must_use]
pub fn looks_like_ffmpeg_format(head: &[u8]) -> bool {
    const ASF: [u8; 16] = [
        0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11, 0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE,
        0x6C,
    ];
    let mp4 = head.len() >= 8 && &head[4..8] == b"ftyp";
    let asf = head.starts_with(&ASF);
    // ADTS: 12-bit sync, layer 0.
    let adts = head.len() >= 2 && head[0] == 0xFF && head[1] & 0xF6 == 0xF0;
    let ebml = head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]);
    let caf = head.starts_with(b"caff");
    mp4 || asf || adts || ebml || caf
}

/// File extensions of audio formats FFmpeg decodes and the built-in decoders do not (or not
/// fully), for files whose first bytes say nothing (raw AC-3, DTS, ...).
pub const FFMPEG_EXTENSIONS: &[&str] = &[
    "aac", "ac3", "amr", "ape", "dts", "eac3", "m4a", "m4b", "mka", "mp4", "mpc", "opus", "tak",
    "tta", "webm", "wma", "wv", "3gp",
];

/// Whether `path` is worth handing to FFmpeg: its first bytes or its extension name a format
/// FFmpeg decodes. Anything else keeps the built-in decoder's answer without starting a process.
#[must_use]
pub fn is_ffmpeg_candidate(path: &Path) -> bool {
    let by_extension = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| FFMPEG_EXTENSIONS.iter().any(|x| x.eq_ignore_ascii_case(e)));
    by_extension || looks_like_ffmpeg_format(&head(path))
}

/// The fallback [`crate::open`] takes when the built-in decoders answered `first` (an
/// `UnsupportedFormat`) for `path`. Files that are no FFmpeg candidate keep `first`. Otherwise
/// FFmpeg decodes them if it is there, and they fail with [`NEEDS_FFMPEG_MESSAGE`] if not. When
/// FFmpeg fails too, the built-in reason stays first and FFmpeg's follows it.
///
/// # Errors
/// `first` for a file that is no candidate; `UnsupportedFormat` when FFmpeg is missing or cannot
/// decode the file; `Io` when the cache folder cannot be used.
pub fn fallback(
    path: &Path,
    first: AudioFileError,
) -> Result<Box<dyn AudioDecoder>, AudioFileError> {
    if !is_ffmpeg_candidate(path) {
        return Err(first);
    }
    with_installed(&first, |ffmpeg, cache_dir| {
        FfmpegDecoder::open(path, ffmpeg, cache_dir)
    })
}

/// [`fallback`] for an AAC-LC file, served as `described` (see [`FfmpegDecoder::open_described`]).
#[cfg(not(feature = "aac"))]
pub(crate) fn fallback_for(
    path: &Path,
    first: &AudioFileError,
    described: AudioFileInfo,
) -> Result<Box<dyn AudioDecoder>, AudioFileError> {
    with_installed(first, |ffmpeg, cache_dir| {
        FfmpegDecoder::open_described(path, ffmpeg, cache_dir, described)
    })
}

/// Opens a file with the installed FFmpeg and the cache folder of [`setup`].
fn with_installed(
    first: &AudioFileError,
    open: impl FnOnce(&Path, &Path) -> Result<FfmpegDecoder, AudioFileError>,
) -> Result<Box<dyn AudioDecoder>, AudioFileError> {
    let setup = setup();
    match ffmpeg_tools::locate_installed(setup.ffmpeg.as_deref()) {
        Ok(tools) => {
            let cache_dir = setup
                .cache_dir
                .unwrap_or_else(|| std::env::temp_dir().join(DEFAULT_CACHE_FOLDER));
            match open(&tools.ffmpeg, &cache_dir) {
                Ok(dec) => {
                    let limit = setup.cache_limit.unwrap_or(DEFAULT_CACHE_LIMIT);
                    prune_cache(&cache_dir, limit, Some(dec.cached_path()));
                    Ok(Box::new(dec))
                }
                Err(AudioFileError::UnsupportedFormat(why)) => Err(
                    AudioFileError::UnsupportedFormat(format!("{}; {why}", reason(first))),
                ),
                Err(e) => Err(e),
            }
        }
        Err(why) => Err(AudioFileError::UnsupportedFormat(missing_message(why))),
    }
}

/// The message for an FFmpeg that cannot be found: the Settings and environment cases name the
/// location the user chose.
fn missing_message(why: ToolsError) -> String {
    match why {
        ToolsError::Missing => NEEDS_FFMPEG_MESSAGE.to_owned(),
        other => format!("{NEEDS_FFMPEG_MESSAGE} {}", other.message()),
    }
}

/// The text of an `UnsupportedFormat` without its prefix; other errors as displayed.
fn reason(e: &AudioFileError) -> String {
    match e {
        AudioFileError::UnsupportedFormat(m) => m.clone(),
        other => other.to_string(),
    }
}

fn head(path: &Path) -> Vec<u8> {
    let mut buf = vec![0u8; 64];
    let n = File::open(path)
        .and_then(|mut f| f.read(&mut buf))
        .unwrap_or(0);
    buf.truncate(n);
    buf
}

#[cfg(test)]
mod tests;
