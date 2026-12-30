//! MP3 encoding with LAME, kept LGPL-clean: LAME is **never linked statically**.
//!
//! Two back ends, both optional at run time:
//! * [`Mp3Backend::Library`] loads `libmp3lame` dynamically (cargo feature `lame`, `libloading`).
//!   Float samples go straight to LAME (no 16-bit temp file), the Xing/LAME gapless tag is
//!   rewritten at the end of the encode.
//! * [`Mp3Backend::Process`] runs an external `lame` executable (like the legacy app's bundled
//!   `lame.exe`) and streams 16-bit PCM to its stdin, with no fixed 10 s timeout.
//! * [`Mp3Backend::Ffmpeg`] runs the FFmpeg the application already uses for video (its
//!   `libmp3lame` encoder) as a separate process, fed the same way. [`ffmpeg_has_mp3`] says
//!   whether a given FFmpeg build has that encoder.
//!
//! An encode that is dropped before `finish` (a cancelled export) stops the external process
//! and removes the partial file.
//!
//! Defaults follow the legacy export: CBR 320 kbit/s, rate at most 48 kHz. Unlike the legacy
//! path the 16-bit conversion used by the process back end is dithered (TPDF) like every other
//! integer export.

use std::fs::File;
use std::io::{BufWriter, Write};
#[cfg(feature = "lame")]
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use hyperion_core::AudioView;

use crate::pcm::BlockQuantizer;
use crate::quant::LEGACY_DITHER_BLOCK;
use crate::{AudioEncoder, AudioFileError, EncoderConfig, FileFormat, Metadata};

/// Legacy CBR bitrate list (kbit/s) of the MP3 export; the default is the last entry (320).
pub const MP3_CBR_KBPS: [u32; 14] = [
    32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
];

/// Maps `quality` (0..=1, `None` = 320 kbit/s) to an entry of [`MP3_CBR_KBPS`].
pub fn mp3_bitrate_for_quality(quality: Option<f32>) -> u32 {
    match quality {
        None => 320,
        Some(q) => {
            let last = MP3_CBR_KBPS.len() - 1;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let i = (q.clamp(0.0, 1.0) * last as f32).round() as usize;
            MP3_CBR_KBPS[i.min(last)]
        }
    }
}

/// Where LAME comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mp3Backend {
    /// Dynamically loaded `libmp3lame` (`None` = platform default names). Needs feature `lame`.
    Library(Option<PathBuf>),
    /// External `lame` executable.
    Process(PathBuf),
    /// External FFmpeg executable with the `libmp3lame` encoder (separate process, never linked).
    Ffmpeg(PathBuf),
}

/// Whether `ffmpeg -encoders` output lists the `libmp3lame` encoder (the encoder name is the
/// second column of a listing line).
pub fn lists_mp3_encoder(encoders: &str) -> bool {
    encoders
        .lines()
        .any(|line| line.split_whitespace().nth(1) == Some("libmp3lame"))
}

/// Asks the FFmpeg at `ffmpeg` for its encoders and answers whether it can write MP3.
///
/// # Errors
/// `UnsupportedFormat` when the program cannot be started or fails.
pub fn ffmpeg_has_mp3(ffmpeg: &Path) -> Result<bool, AudioFileError> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-encoders"])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    no_console_window(&mut cmd);
    let out = cmd.output().map_err(|e| {
        AudioFileError::UnsupportedFormat(format!("cannot start {}: {e}", ffmpeg.display()))
    })?;
    if !out.status.success() {
        return Err(AudioFileError::UnsupportedFormat(format!(
            "{} -encoders exited with {}",
            ffmpeg.display(),
            out.status
        )));
    }
    Ok(lists_mp3_encoder(&String::from_utf8_lossy(&out.stdout)))
}

/// Console programs open a console window of their own when the application has none.
pub(crate) fn no_console_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW.
        cmd.creation_flags(0x0800_0000);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// The FFmpeg command line that reads 16-bit PCM from stdin and writes `path` as MP3.
fn ffmpeg_command(
    exe: &Path,
    path: &Path,
    cfg: &EncoderConfig,
    vbr_quality: Option<u8>,
) -> Command {
    let mut cmd = Command::new(exe);
    cmd.args(["-hide_banner", "-loglevel", "error", "-f", "s16le", "-ar"])
        .arg(cfg.sample_rate.to_string())
        .arg("-ac")
        .arg(cfg.channels.to_string())
        .args(["-i", "pipe:0", "-c:a", "libmp3lame"]);
    match vbr_quality {
        Some(q) => {
            cmd.args(["-q:a", &q.min(9).to_string()]);
        }
        None => {
            cmd.args([
                "-b:a",
                &format!("{}k", mp3_bitrate_for_quality(cfg.quality)),
            ]);
        }
    }
    for key in ["title", "artist", "album"] {
        if let Some((_, v)) = cfg.metadata.tags.iter().find(|(k, _)| k == key) {
            cmd.arg("-metadata").arg(format!("{key}={v}"));
        }
    }
    if let Some(bpm) = cfg.metadata.tempo_bpm {
        cmd.arg("-metadata").arg(format!("TBPM={}", bpm.round()));
    }
    // As a `file:` URL: a name such as `Take 1: final.mp3` is not a protocol.
    cmd.args(["-id3v2_version", "3", "-f", "mp3", "-y"])
        .arg(crate::ffmpeg_dec::file_url(path));
    cmd
}

/// MP3-specific options beyond [`EncoderConfig`].
#[derive(Debug, Clone, PartialEq)]
pub struct Mp3Options {
    /// LAME back end.
    pub backend: Mp3Backend,
    /// Variable bitrate quality 0 (best) ..= 9 instead of CBR; `None` = CBR from `quality`.
    pub vbr_quality: Option<u8>,
}

fn io_err(e: &std::io::Error) -> AudioFileError {
    AudioFileError::Io(e.to_string())
}

fn validate(cfg: &EncoderConfig) -> Result<(), AudioFileError> {
    if cfg.format != FileFormat::Mp3 {
        return Err(AudioFileError::InvalidConfig(
            "Mp3Encoder writes MP3 only".to_owned(),
        ));
    }
    if !(1..=2).contains(&cfg.channels) {
        return Err(AudioFileError::InvalidConfig(
            "MP3 supports mono or stereo".to_owned(),
        ));
    }
    if !(8_000..=48_000).contains(&cfg.sample_rate) {
        return Err(AudioFileError::InvalidConfig(
            "MP3 sample rate must be 8000..=48000 Hz; resample first".to_owned(),
        ));
    }
    Ok(())
}

/// ID3v2.3 tag for the common text frames, `TBPM` and `TKEY`. Empty if there is nothing to write.
#[cfg_attr(not(feature = "lame"), allow(dead_code))]
fn id3v2(m: &Metadata) -> Vec<u8> {
    let mut frames = Vec::new();
    let mut text = |id: &[u8; 4], value: &str| {
        // Encoding byte 1 = UTF-16 with BOM (v2.3 has no UTF-8).
        let mut body = vec![1u8, 0xFF, 0xFE];
        for u in value.encode_utf16() {
            body.extend_from_slice(&u.to_le_bytes());
        }
        body.extend_from_slice(&[0, 0]);
        frames.extend_from_slice(id);
        frames.extend_from_slice(&u32::try_from(body.len()).unwrap_or(0).to_be_bytes());
        frames.extend_from_slice(&[0, 0]);
        frames.extend_from_slice(&body);
    };
    for (id, key) in [
        (b"TIT2", "title"),
        (b"TPE1", "artist"),
        (b"TALB", "album"),
        (b"TCOP", "copyright"),
        (b"TKEY", "key"),
    ] {
        if let Some((_, v)) = m.tags.iter().find(|(k, _)| k == key) {
            text(id, v);
        }
    }
    if let Some(bpm) = m.tempo_bpm {
        text(b"TBPM", &format!("{}", bpm.round()));
    }
    if frames.is_empty() {
        return Vec::new();
    }
    let size = frames.len();
    let mut out = b"ID3\x03\x00\x00".to_vec();
    // Synchsafe size.
    for shift in [21, 14, 7, 0] {
        out.push(u8::try_from((size >> shift) & 0x7F).unwrap_or(0));
    }
    out.extend_from_slice(&frames);
    out
}

#[cfg(feature = "lame")]
mod dynlib {
    use std::ffi::{c_int, c_void};
    use std::path::Path;

    use libloading::{Library, Symbol};

    use crate::AudioFileError;

    type Init = unsafe extern "C" fn() -> *mut c_void;
    type Close = unsafe extern "C" fn(*mut c_void) -> c_int;
    type SetInt = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
    type InitParams = unsafe extern "C" fn(*mut c_void) -> c_int;
    type EncodeFloat =
        unsafe extern "C" fn(*mut c_void, *const f32, *const f32, c_int, *mut u8, c_int) -> c_int;
    type Flush = unsafe extern "C" fn(*mut c_void, *mut u8, c_int) -> c_int;
    type TagFrame = unsafe extern "C" fn(*mut c_void, *mut u8, usize) -> usize;

    /// A loaded `libmp3lame` and the entry points we use.
    pub(super) struct Lame {
        // Keeps the library mapped while any function pointer is alive.
        _lib: Library,
        pub(super) init: Init,
        pub(super) close: Close,
        pub(super) set_in_samplerate: SetInt,
        pub(super) set_num_channels: SetInt,
        pub(super) set_brate: SetInt,
        pub(super) set_vbr: SetInt,
        pub(super) set_vbr_quality: SetInt,
        pub(super) set_quality: SetInt,
        pub(super) init_params: InitParams,
        pub(super) encode_float: EncodeFloat,
        pub(super) flush: Flush,
        pub(super) tag_frame: TagFrame,
    }

    fn default_names() -> &'static [&'static str] {
        if cfg!(windows) {
            &["libmp3lame.dll", "libmp3lame-0.dll", "lame_enc.dll"]
        } else if cfg!(target_os = "macos") {
            &["libmp3lame.dylib", "libmp3lame.0.dylib"]
        } else {
            &["libmp3lame.so.0", "libmp3lame.so"]
        }
    }

    impl Lame {
        pub(super) fn load(path: Option<&Path>) -> Result<Self, AudioFileError> {
            let candidates: Vec<std::ffi::OsString> = match path {
                Some(p) => vec![p.as_os_str().to_owned()],
                None => default_names().iter().map(Into::into).collect(),
            };
            let mut last = String::from("no candidate");
            for name in candidates {
                // SAFETY: loading a shared library runs its initializers; the caller chose the
                // library (an explicit path or the platform's LAME name) and LAME has none that
                // depend on our state.
                match unsafe { Library::new(&name) } {
                    Ok(lib) => return Self::bind(lib),
                    Err(e) => last = e.to_string(),
                }
            }
            Err(AudioFileError::UnsupportedFormat(format!(
                "libmp3lame not found: {last}"
            )))
        }

        fn bind(lib: Library) -> Result<Self, AudioFileError> {
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    // SAFETY: the symbol is looked up by its documented LAME API name and the
                    // function pointer type matches `lame.h`.
                    let s: Symbol<'_, $ty> = unsafe { lib.get($name) }.map_err(|e| {
                        AudioFileError::UnsupportedFormat(format!(
                            "libmp3lame is missing a symbol: {e}"
                        ))
                    })?;
                    *s
                }};
            }
            let init = sym!(b"lame_init\0", Init);
            let close = sym!(b"lame_close\0", Close);
            let set_in_samplerate = sym!(b"lame_set_in_samplerate\0", SetInt);
            let set_num_channels = sym!(b"lame_set_num_channels\0", SetInt);
            let set_brate = sym!(b"lame_set_brate\0", SetInt);
            let set_vbr = sym!(b"lame_set_VBR\0", SetInt);
            let set_vbr_quality = sym!(b"lame_set_VBR_q\0", SetInt);
            let set_quality = sym!(b"lame_set_quality\0", SetInt);
            let init_params = sym!(b"lame_init_params\0", InitParams);
            let encode_float = sym!(b"lame_encode_buffer_ieee_float\0", EncodeFloat);
            let flush = sym!(b"lame_encode_flush\0", Flush);
            let tag_frame = sym!(b"lame_get_lametag_frame\0", TagFrame);
            Ok(Self {
                _lib: lib,
                init,
                close,
                set_in_samplerate,
                set_num_channels,
                set_brate,
                set_vbr,
                set_vbr_quality,
                set_quality,
                init_params,
                encode_float,
                flush,
                tag_frame,
            })
        }
    }
}

/// LAME encoder instance behind the dynamic-library back end.
#[cfg(feature = "lame")]
struct LibEncoder {
    lame: dynlib::Lame,
    gfp: *mut std::ffi::c_void,
    out: Vec<u8>,
}

// SAFETY: a LAME handle is only used through `&mut self` by one thread at a time; LAME has no
// thread affinity.
#[cfg(feature = "lame")]
unsafe impl Send for LibEncoder {}

#[cfg(feature = "lame")]
impl Drop for LibEncoder {
    fn drop(&mut self) {
        // SAFETY: `gfp` came from `lame_init` and is closed exactly once, here.
        unsafe {
            (self.lame.close)(self.gfp);
        }
    }
}

enum Engine {
    #[cfg(feature = "lame")]
    Lib(LibEncoder),
    Process {
        child: Child,
        quant: BlockQuantizer,
        bytes: Vec<u8>,
        channels: usize,
        /// The program's name in errors.
        program: &'static str,
    },
}

/// MP3 encoder (see the module docs for the back ends).
#[cfg_attr(not(feature = "lame"), allow(dead_code))]
pub struct Mp3Encoder {
    engine: Engine,
    sink: Option<BufWriter<File>>,
    path: PathBuf,
    channels: usize,
    /// Offset of the first MP3 frame (after the ID3v2 tag).
    frame_offset: u64,
    /// `finish` ran: dropping keeps the file.
    finished: bool,
}

impl std::fmt::Debug for Mp3Encoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mp3Encoder")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl Mp3Encoder {
    /// Creates `path` and starts an MP3 encode.
    ///
    /// # Errors
    /// `InvalidConfig` for unsupported settings, `UnsupportedFormat` if LAME cannot be loaded or
    /// started, `Io` for file errors.
    pub fn create(
        path: impl AsRef<Path>,
        cfg: &EncoderConfig,
        opts: &Mp3Options,
    ) -> Result<Self, AudioFileError> {
        validate(cfg)?;
        let path = path.as_ref().to_path_buf();
        let channels = usize::from(cfg.channels);
        let kbps = mp3_bitrate_for_quality(cfg.quality);
        let (exe, program, mut cmd) = match &opts.backend {
            Mp3Backend::Ffmpeg(exe) => (
                exe,
                "ffmpeg",
                ffmpeg_command(exe, &path, cfg, opts.vbr_quality),
            ),
            Mp3Backend::Process(exe) => {
                let mut cmd = Command::new(exe);
                cmd.args(["-r", "-s"])
                    .arg(format!("{}", f64::from(cfg.sample_rate) / 1000.0))
                    .args(["--signed", "--little-endian", "--bitwidth", "16", "-m"])
                    .arg(if channels == 1 { "m" } else { "j" })
                    .arg("--quiet");
                match opts.vbr_quality {
                    Some(q) => {
                        cmd.args(["-V", &q.min(9).to_string()]);
                    }
                    None => {
                        cmd.args(["--cbr", "-b", &kbps.to_string()]);
                    }
                }
                if channels == 1 {
                    cmd.args(["-a"]);
                }
                if let Some(bpm) = cfg.metadata.tempo_bpm {
                    cmd.args(["--tv", &format!("TBPM={}", bpm.round())]);
                }
                for (flag, key) in [("--tt", "title"), ("--ta", "artist"), ("--tl", "album")] {
                    if let Some((_, v)) = cfg.metadata.tags.iter().find(|(k, _)| k == key) {
                        cmd.args([flag, v]);
                    }
                }
                cmd.args(["--add-id3v2", "-"]).arg(&path);
                (exe, "lame", cmd)
            }
            Mp3Backend::Library(lib_path) => {
                return Self::create_library(path, cfg, opts, lib_path.as_deref());
            }
        };
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        no_console_window(&mut cmd);
        let child = cmd.spawn().map_err(|e| {
            AudioFileError::UnsupportedFormat(format!("cannot start {}: {e}", exe.display()))
        })?;
        Ok(Self {
            engine: Engine::Process {
                child,
                quant: BlockQuantizer::new(16, channels, cfg.dither),
                bytes: Vec::with_capacity(2 * channels * LEGACY_DITHER_BLOCK),
                channels,
                program,
            },
            sink: None,
            path,
            channels,
            frame_offset: 0,
            finished: false,
        })
    }

    /// The dynamically loaded LAME back end.
    #[cfg(feature = "lame")]
    fn create_library(
        path: PathBuf,
        cfg: &EncoderConfig,
        opts: &Mp3Options,
        lib_path: Option<&Path>,
    ) -> Result<Self, AudioFileError> {
        let channels = usize::from(cfg.channels);
        let kbps = mp3_bitrate_for_quality(cfg.quality);
        let lame = dynlib::Lame::load(lib_path)?;
        // SAFETY: `lame_init` takes no arguments and returns an owned handle or null.
        let gfp = unsafe { (lame.init)() };
        if gfp.is_null() {
            return Err(AudioFileError::UnsupportedFormat(
                "lame_init failed".to_owned(),
            ));
        }
        let enc = LibEncoder {
            lame,
            gfp,
            out: vec![0u8; 1 << 16],
        };
        let rate = c_int_from(cfg.sample_rate)?;
        let set =
            |f: unsafe extern "C" fn(*mut std::ffi::c_void, std::ffi::c_int) -> std::ffi::c_int,
             v: i32|
             -> Result<(), AudioFileError> {
                // SAFETY: `gfp` is a valid, not yet initialised LAME handle.
                let r = unsafe { f(enc.gfp, v) };
                (r >= 0).then_some(()).ok_or_else(|| {
                    AudioFileError::InvalidConfig("LAME rejected a setting".to_owned())
                })
            };
        set(enc.lame.set_in_samplerate, rate)?;
        set(enc.lame.set_num_channels, i32::from(cfg.channels))?;
        set(enc.lame.set_quality, 2)?;
        match opts.vbr_quality {
            Some(q) => {
                set(enc.lame.set_vbr, 4)?; // vbr_mtrh
                set(enc.lame.set_vbr_quality, i32::from(q.min(9)))?;
            }
            None => {
                set(enc.lame.set_vbr, 0)?; // vbr_off: CBR
                set(enc.lame.set_brate, i32::try_from(kbps).unwrap_or(320))?;
            }
        }
        // SAFETY: all parameters were set on a valid handle.
        if unsafe { (enc.lame.init_params)(enc.gfp) } < 0 {
            return Err(AudioFileError::InvalidConfig(
                "lame_init_params failed".to_owned(),
            ));
        }
        let file = File::create(&path).map_err(|e| io_err(&e))?;
        let id3 = id3v2(&cfg.metadata);
        // From here on a failure drops the encoder, which removes the file.
        let mut encoder = Self {
            engine: Engine::Lib(enc),
            sink: Some(BufWriter::with_capacity(1 << 20, file)),
            path,
            channels,
            frame_offset: id3.len() as u64,
            finished: false,
        };
        if let Some(sink) = encoder.sink.as_mut() {
            sink.write_all(&id3).map_err(|e| io_err(&e))?;
        }
        Ok(encoder)
    }

    /// The dynamically loaded LAME back end (not in this build).
    #[cfg(not(feature = "lame"))]
    fn create_library(
        _path: PathBuf,
        _cfg: &EncoderConfig,
        _opts: &Mp3Options,
        _lib_path: Option<&Path>,
    ) -> Result<Self, AudioFileError> {
        Err(AudioFileError::UnsupportedFormat(
            "dynamic LAME needs the `lame` cargo feature".to_owned(),
        ))
    }
}

impl Drop for Mp3Encoder {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        // Dropped before `finish` (a cancelled export): stop the encoder process and leave no
        // partial file behind.
        match &mut self.engine {
            Engine::Process { child, .. } => {
                drop(child.stdin.take());
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(&self.path);
            }
            #[cfg(feature = "lame")]
            Engine::Lib(_) => {
                // Closed first: Windows does not remove an open file.
                drop(self.sink.take());
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

#[cfg(feature = "lame")]
fn c_int_from(v: u32) -> Result<i32, AudioFileError> {
    i32::try_from(v).map_err(|_| AudioFileError::InvalidConfig("value out of range".to_owned()))
}

impl AudioEncoder for Mp3Encoder {
    fn write(&mut self, input: &AudioView<'_>) -> Result<(), AudioFileError> {
        match &mut self.engine {
            #[cfg(feature = "lame")]
            Engine::Lib(enc) => {
                let frames = input.frames();
                let l = input.get_channel(0);
                let r = input.get_channel(1).or(l);
                let (Some(l), Some(r)) = (l, r) else {
                    return Ok(());
                };
                let mut at = 0;
                while at < frames {
                    let n = (frames - at).min(16_384);
                    // LAME's documented worst case output size: 1.25 * samples + 7200.
                    let need = n * 5 / 4 + 7200;
                    if enc.out.len() < need {
                        enc.out.resize(need, 0);
                    }
                    // SAFETY: `l`/`r` point at `n` readable f32 samples (slices of this view),
                    // and `out` holds at least the documented worst-case number of bytes.
                    let bytes = unsafe {
                        (enc.lame.encode_float)(
                            enc.gfp,
                            l[at..].as_ptr(),
                            r[at..].as_ptr(),
                            i32::try_from(n).unwrap_or(0),
                            enc.out.as_mut_ptr(),
                            i32::try_from(enc.out.len()).unwrap_or(0),
                        )
                    };
                    let bytes = usize::try_from(bytes).map_err(|_| {
                        AudioFileError::Corrupt(format!("LAME encode error {bytes}"))
                    })?;
                    if let Some(sink) = self.sink.as_mut() {
                        sink.write_all(&enc.out[..bytes]).map_err(|e| io_err(&e))?;
                    }
                    at += n;
                }
                Ok(())
            }
            Engine::Process {
                child,
                quant,
                bytes,
                channels,
                program,
            } => {
                let Some(stdin) = child.stdin.as_mut() else {
                    return Err(AudioFileError::Io(format!("{program} stdin closed")));
                };
                let channels = *channels;
                quant.push(input, |planes, n| {
                    bytes.clear();
                    for i in 0..n {
                        for ch in 0..channels {
                            let q = planes[ch * LEGACY_DITHER_BLOCK + i];
                            bytes.extend_from_slice(&q.to_le_bytes()[..2]);
                        }
                    }
                    stdin.write_all(bytes).map_err(|e| io_err(&e))
                })
            }
        }
    }

    fn finish(mut self: Box<Self>) -> Result<(), AudioFileError> {
        match &mut self.engine {
            #[cfg(feature = "lame")]
            Engine::Lib(enc) => {
                let mut sink = self
                    .sink
                    .take()
                    .ok_or_else(|| AudioFileError::Io("sink closed".to_owned()))?;
                enc.out.resize(7200, 0);
                // SAFETY: `out` has the 7200 bytes LAME documents as sufficient for the flush.
                let n = unsafe {
                    (enc.lame.flush)(
                        enc.gfp,
                        enc.out.as_mut_ptr(),
                        i32::try_from(enc.out.len()).unwrap_or(0),
                    )
                };
                let n = usize::try_from(n)
                    .map_err(|_| AudioFileError::Corrupt(format!("LAME flush error {n}")))?;
                sink.write_all(&enc.out[..n]).map_err(|e| io_err(&e))?;
                // Replace the placeholder first frame with the Xing/LAME tag (gapless info).
                let mut tag = vec![0u8; 1 << 14];
                // SAFETY: the buffer length is passed alongside the pointer.
                let tag_len = unsafe { (enc.lame.tag_frame)(enc.gfp, tag.as_mut_ptr(), tag.len()) };
                if tag_len > 0 && tag_len <= tag.len() {
                    sink.seek(SeekFrom::Start(self.frame_offset))
                        .map_err(|e| io_err(&e))?;
                    sink.write_all(&tag[..tag_len]).map_err(|e| io_err(&e))?;
                }
                sink.flush().map_err(|e| io_err(&e))?;
                self.finished = true;
                Ok(())
            }
            Engine::Process {
                child,
                quant,
                bytes,
                channels,
                program,
            } => {
                let channels = *channels;
                let program = *program;
                {
                    let Some(stdin) = child.stdin.as_mut() else {
                        return Err(AudioFileError::Io(format!("{program} stdin closed")));
                    };
                    quant.finish(|planes, n| {
                        bytes.clear();
                        for i in 0..n {
                            for ch in 0..channels {
                                let q = planes[ch * LEGACY_DITHER_BLOCK + i];
                                bytes.extend_from_slice(&q.to_le_bytes()[..2]);
                            }
                        }
                        stdin.write_all(bytes).map_err(|e| io_err(&e))
                    })?;
                }
                drop(child.stdin.take());
                let status = child.wait().map_err(|e| io_err(&e))?;
                self.finished = true;
                if !status.success() {
                    let _ = std::fs::remove_file(&self.path);
                    return Err(AudioFileError::Corrupt(format!(
                        "{program} exited with {status}"
                    )));
                }
                let _ = self.channels;
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitrate_mapping_matches_the_legacy_cbr_list() {
        assert_eq!(mp3_bitrate_for_quality(None), 320);
        assert_eq!(mp3_bitrate_for_quality(Some(0.0)), 32);
        assert_eq!(mp3_bitrate_for_quality(Some(1.0)), 320);
        assert_eq!(mp3_bitrate_for_quality(Some(8.0 / 13.0)), 128);
    }

    #[test]
    fn id3_tag_has_a_valid_synchsafe_size() {
        let m = Metadata {
            tags: vec![("title".to_owned(), "Kick".to_owned())],
            tempo_bpm: Some(127.6),
            ..Metadata::default()
        };
        let tag = id3v2(&m);
        assert_eq!(&tag[0..3], b"ID3");
        let size = (usize::from(tag[6]) << 21)
            | (usize::from(tag[7]) << 14)
            | (usize::from(tag[8]) << 7)
            | usize::from(tag[9]);
        assert_eq!(size, tag.len() - 10);
        assert!(tag.windows(4).any(|w| w == b"TBPM"));
        assert!(id3v2(&Metadata::default()).is_empty());
    }

    #[test]
    fn config_validation() {
        let mut cfg = EncoderConfig {
            format: FileFormat::Mp3,
            sample_rate: 96_000,
            channels: 2,
            encoding: crate::SampleEncoding::Compressed,
            quality: None,
            dither: crate::Dither::Tpdf,
            metadata: Metadata::default(),
        };
        assert!(validate(&cfg).is_err());
        cfg.sample_rate = 44_100;
        assert!(validate(&cfg).is_ok());
        cfg.channels = 6;
        assert!(validate(&cfg).is_err());
    }

    #[test]
    fn the_encoder_listing_is_read_by_its_name_column() {
        let listing = " A....D aac                  AAC (Advanced Audio Coding)
                        A....D libmp3lame           libmp3lame MP3 (MPEG audio layer 3) (codec mp3)
";
        assert!(lists_mp3_encoder(listing));
        assert!(!lists_mp3_encoder(
            " A....D aac  AAC
 A....D mp2  MP2 (libmp3lame not here)
"
        ));
        assert!(!lists_mp3_encoder(""));
    }

    #[test]
    fn missing_ffmpeg_is_reported_not_panicked() {
        assert!(ffmpeg_has_mp3(Path::new("definitely-not-ffmpeg-xyz")).is_err());
    }

    #[test]
    fn missing_executable_is_reported_not_panicked() {
        let cfg = EncoderConfig {
            format: FileFormat::Mp3,
            sample_rate: 44_100,
            channels: 2,
            encoding: crate::SampleEncoding::Compressed,
            quality: None,
            dither: crate::Dither::None,
            metadata: Metadata::default(),
        };
        let opts = Mp3Options {
            backend: Mp3Backend::Process(PathBuf::from("definitely-not-lame-xyz")),
            vbr_quality: None,
        };
        let err = Mp3Encoder::create(std::env::temp_dir().join("x.mp3"), &cfg, &opts).unwrap_err();
        assert!(matches!(err, AudioFileError::UnsupportedFormat(_)), "{err}");
    }

    /// A stand-in for `libmp3lame` with the entry points used here: every encode call writes one byte
    /// per sample frame.
    #[cfg(feature = "lame")]
    const STUB_LAME: &str = r#"
use std::ffi::{c_int, c_void};
type H = *mut c_void;
#[no_mangle] pub extern "C" fn lame_init() -> H { Box::into_raw(Box::new(0i32)).cast() }
#[no_mangle] pub unsafe extern "C" fn lame_close(h: H) -> c_int { drop(Box::from_raw(h.cast::<i32>())); 0 }
#[no_mangle] pub extern "C" fn lame_set_in_samplerate(_: H, _: c_int) -> c_int { 0 }
#[no_mangle] pub extern "C" fn lame_set_num_channels(_: H, _: c_int) -> c_int { 0 }
#[no_mangle] pub unsafe extern "C" fn lame_set_brate(h: H, v: c_int) -> c_int { *h.cast::<i32>() = v; 0 }
#[no_mangle] pub extern "C" fn lame_set_VBR(_: H, _: c_int) -> c_int { 0 }
#[no_mangle] pub extern "C" fn lame_set_VBR_q(_: H, _: c_int) -> c_int { 0 }
#[no_mangle] pub extern "C" fn lame_set_quality(_: H, _: c_int) -> c_int { 0 }
#[no_mangle] pub extern "C" fn lame_init_params(_: H) -> c_int { 0 }
#[no_mangle] pub unsafe extern "C" fn lame_encode_buffer_ieee_float(
    _: H, _: *const f32, _: *const f32, n: c_int, out: *mut u8, _: c_int) -> c_int {
    std::ptr::write_bytes(out, 0x55, n as usize); n }
// The flush fails at the lowest bit rate, so a test can ask for an error.
#[no_mangle] pub unsafe extern "C" fn lame_encode_flush(h: H, _: *mut u8, _: c_int) -> c_int {
    if *h.cast::<i32>() == 32 { -3 } else { 0 } }
#[no_mangle] pub extern "C" fn lame_get_lametag_frame(_: H, _: *mut u8, _: usize) -> usize { 0 }
"#;

    /// An encode with the LAME library that is dropped or fails leaves no partial file; a
    /// finished one keeps its file.
    #[cfg(feature = "lame")]
    #[test]
    fn a_dropped_library_encode_leaves_no_partial_file() {
        let dir = std::env::temp_dir().join(format!("hyperion-stub-lame-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("stub.rs");
        std::fs::write(&source, STUB_LAME).unwrap();
        let library = dir.join(format!("stub{}", std::env::consts::DLL_SUFFIX));
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let built = Command::new(rustc)
            .args([
                "--edition",
                "2021",
                "--crate-type",
                "cdylib",
                "-A",
                "warnings",
                "-o",
            ])
            .arg(&library)
            .arg(&source)
            .status()
            .unwrap();
        assert!(built.success(), "the stand-in library builds");
        let opts = Mp3Options {
            backend: Mp3Backend::Library(Some(library)),
            vbr_quality: None,
        };
        let sound = hyperion_core::AudioBuffer::new(2, 44_100);
        let encode = |name: &str, quality: f32| {
            let path = dir.join(name);
            let cfg = EncoderConfig {
                format: FileFormat::Mp3,
                sample_rate: 44_100,
                channels: 2,
                encoding: crate::SampleEncoding::Compressed,
                quality: Some(quality),
                dither: crate::Dither::None,
                metadata: Metadata::default(),
            };
            let mut encoder = Box::new(Mp3Encoder::create(&path, &cfg, &opts).unwrap());
            encoder.write(&sound.view()).unwrap();
            assert!(path.exists(), "the encode writes its file");
            (path, encoder)
        };
        let (cancelled, encoder) = encode("cancelled.mp3", 1.0);
        drop(encoder);
        assert!(!cancelled.exists(), "a cancelled encode leaves nothing");
        let (failed, encoder) = encode("failed.mp3", 0.0);
        assert!(encoder.finish().is_err());
        assert!(!failed.exists(), "a failed encode leaves nothing");
        let (done, encoder) = encode("done.mp3", 1.0);
        encoder.finish().unwrap();
        assert_eq!(std::fs::metadata(&done).unwrap().len(), 44_100);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_output_name_is_never_read_as_a_protocol_or_an_option() {
        let cfg = EncoderConfig {
            format: FileFormat::Mp3,
            sample_rate: 44_100,
            channels: 2,
            encoding: crate::SampleEncoding::Compressed,
            quality: None,
            dither: crate::Dither::None,
            metadata: Metadata::default(),
        };
        for name in ["Take 1: final.mp3", "-y.mp3", "plain.mp3"] {
            let cmd = ffmpeg_command(Path::new("ffmpeg"), Path::new(name), &cfg, None);
            assert_eq!(
                cmd.get_args().last().unwrap().to_str(),
                Some(format!("file:{name}").as_str())
            );
        }
    }
}
