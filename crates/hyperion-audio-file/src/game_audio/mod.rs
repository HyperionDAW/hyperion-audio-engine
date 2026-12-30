//! Game audio export: a folder of loops that game engines play seamlessly on their own.
//!
//! [`write_game_pack`] turns caller-rendered audio (the music render plus optional per-track
//! stems, each rendered with a tail past the loop end) into:
//!
//! ```text
//! <Title> - Game Audio/
//!   <Title>.wav          PCM with the loop in its `smpl` chunk (loop end = last frame, inclusive)
//!   <Title>.ogg          Ogg Vorbis with LOOPSTART / LOOPLENGTH comments
//!   <Title>.ogg.import   Godot 4 import settings (loop offset, bpm, bar beats)
//!   Stems/<Track>.wav|.ogg
//!   <Title>.vgm          SN76489 register log of the instrument tracks' notes (optional)
//!   Unity/HyperionLoop.cs, GameMaker/hyperion_loops.gml
//!   game_audio.json      "hyperion-game-audio/1" manifest
//! ```
//!
//! The tail past the loop end is folded onto the loop start ([`crate::loop_fold`]) so each loop
//! is seamless. Every audio file goes through a hidden `.part` sibling and an atomic move; a
//! failure or cancel removes the whole new folder, so no half export is left behind.
//!
//! Behaviour follows the legacy export: 48 kHz and 16-bit defaults, Ogg at libvorbis quality 0.6,
//! stereo output (mono renders are duplicated), stem names made unique case-insensitively with "
//! 2", " 3", ... Rendering is the caller's (offline render driven by the export dialog);
//! this module owns everything from rendered PCM to files.

pub mod legacy_text;
pub mod vgm;

#[cfg(test)]
mod tests;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use hyperion_core::{AudioBuffer, AudioView};

use crate::loop_fold::fold_loop_tail;
use crate::transcode::part_path;
use crate::{
    AudioFileError, Dither, EncoderConfig, EncoderOptions, FileFormat, LoopRegion, Metadata,
    SampleEncoding, create_encoder,
};

/// Ogg Vorbis quality of the legacy game export (libvorbis quality 0.6).
pub const GAME_OGG_QUALITY: f32 = 0.6;

/// Export settings. Seconds are relative to the start of the rendered audio.
#[derive(Debug, Clone, PartialEq)]
pub struct GameExportOptions {
    /// Title (file names, tags, manifest).
    pub title: String,
    /// Sample rate of the rendered audio and the output files.
    pub sample_rate: u32,
    /// WAV bit depth: 16 or 24 (integer) or 32 (float).
    pub bit_depth: u16,
    /// Loop start (seconds).
    pub loop_start_seconds: f64,
    /// Loop end (seconds); the files end here.
    pub loop_end_seconds: f64,
    /// Write WAV files.
    pub wav: bool,
    /// Write Ogg Vorbis files (needs the `vorbis` feature).
    pub ogg: bool,
    /// Write a VGM file from [`Self::vgm_notes`].
    pub vgm: bool,
    /// Write `Unity/HyperionLoop.cs`.
    pub unity: bool,
    /// Write `<Title>.ogg.import` next to each Ogg file.
    pub godot: bool,
    /// Write `GameMaker/hyperion_loops.gml`.
    pub game_maker: bool,
    /// Tempo (manifest, Godot import).
    pub bpm: f64,
    /// Time signature numerator.
    pub numerator: u32,
    /// Time signature denominator.
    pub denominator: u32,
    /// Musical key, if known (manifest).
    pub key: String,
    /// Notes for the VGM file, seconds from the render start.
    pub vgm_notes: Vec<vgm::Note>,
    /// GD3 date of the VGM file (`YYYY-MM-DD`); `None` uses today's date (UTC).
    pub vgm_date: Option<String>,
}

impl Default for GameExportOptions {
    fn default() -> Self {
        Self {
            title: "Untitled".to_owned(),
            sample_rate: 48_000,
            bit_depth: 16,
            loop_start_seconds: 0.0,
            loop_end_seconds: 2.0,
            wav: true,
            ogg: true,
            vgm: false,
            unity: true,
            godot: true,
            game_maker: true,
            bpm: 120.0,
            numerator: 4,
            denominator: 4,
            key: String::new(),
            vgm_notes: Vec::new(),
            vgm_date: None,
        }
    }
}

/// A rendered stem: display name (usually the track name) and its audio.
#[derive(Debug, Clone, Copy)]
pub struct GameStem<'a> {
    /// Track name; becomes the file name (made legal and unique).
    pub name: &'a str,
    /// Rendered audio including the tail.
    pub audio: AudioView<'a>,
}

/// Result of [`write_game_pack`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GamePackReport {
    /// The new folder (removed again when `cancelled`).
    pub folder: PathBuf,
    /// Files written, in order.
    pub files: Vec<PathBuf>,
    /// Non-fatal notes for the user (silent VGM, stolen voices).
    pub warnings: Vec<String>,
    /// The export was cancelled; nothing is left on disk.
    pub cancelled: bool,
}

/// One entry of the "hyperion-game-audio/1" manifest.
#[derive(Debug, Clone, PartialEq)]
pub struct ManifestFile {
    /// Path relative to the pack folder, `/`-separated.
    pub path: String,
    /// `music`, `stem` or `vgm`.
    pub role: &'static str,
    /// Track name for stems.
    pub track: String,
    /// Channel count.
    pub channels: u16,
    /// Sample rate.
    pub sample_rate: u32,
    /// Length in samples.
    pub length_samples: u64,
    /// Loop in samples, if any.
    pub loop_region: Option<LoopRegion>,
}

/// Engine-safe identifier: ASCII letters and digits, `_` elsewhere (runs collapsed, trimmed),
/// lower case, prefixed with `loop_` when empty or starting with a digit.
#[must_use]
pub fn identifier(name: &str) -> String {
    let mut id = String::with_capacity(name.len());
    for c in name.chars() {
        let c = if c.is_ascii_alphanumeric() { c } else { '_' };
        if !(c == '_' && id.ends_with('_')) {
            id.push(c.to_ascii_lowercase());
        }
    }
    let id = id.trim_matches('_');
    if id.is_empty() || id.starts_with(|c: char| c.is_ascii_digit()) {
        format!("loop_{id}")
    } else {
        id.to_owned()
    }
}

/// Godot 4 import settings for an Ogg Vorbis stream with its loop (Godot reads the WAV `smpl`
/// loop itself).
#[must_use]
pub fn godot_ogg_import(loop_offset_seconds: f64, bpm: f64, bar_beats: u32) -> String {
    format!(
        "[remap]\n\nimporter=\"oggvorbisstr\"\ntype=\"AudioStreamOggVorbis\"\n\n[params]\n\n\
         loop=true\nloop_offset={loop_offset_seconds:.6}\nbpm={bpm:.3}\nbeat_count=0\n\
         bar_beats={bar_beats}\n"
    )
}

/// Unity component that keeps an `AudioSource` inside the loop points (Unity clips carry none).
#[must_use]
pub fn unity_loop_script(loop_start: u64, loop_end: u64) -> String {
    format!(
        "// Generated by HyperION DAW. Loops an AudioSource between the loop points written next to the audio\n\
         // (game_audio.json, in samples at the clip's rate). Add it to the GameObject with the AudioSource;\n\
         // the defaults are the main loop's points, stems list their own in game_audio.json.\n\
         using UnityEngine;\n\n\
         [RequireComponent(typeof(AudioSource))]\n\
         public class HyperionLoop : MonoBehaviour\n{{\n\
         \x20   public int loopStartSamples = {loop_start};\n\
         \x20   public int loopEndSamples = {loop_end};\n\
         \x20   AudioSource source;\n\
         \x20   int last;\n\n\
         \x20   void Awake()\n    {{\n        source = GetComponent<AudioSource>();\n        source.loop = true; // the clip ends at the loop end\n    }}\n\n\
         \x20   void Update()\n    {{\n\
         \x20       if (!source.isPlaying || loopEndSamples <= loopStartSamples) return;\n\
         \x20       int t = source.timeSamples;\n\
         \x20       if (t >= loopEndSamples) source.timeSamples = loopStartSamples + (t - loopEndSamples);\n\
         \x20       else if (t < last && loopStartSamples > 0) source.timeSamples = loopStartSamples + t; // wrapped past the end\n\
         \x20       last = source.timeSamples;\n    }}\n}}\n"
    )
}

/// GameMaker (2023.1+) function that sets the loop points of a sound asset, in seconds.
#[must_use]
pub fn game_maker_loop_script(
    function: &str,
    loop_start_seconds: f64,
    loop_end_seconds: f64,
) -> String {
    format!(
        "/// Generated by HyperION DAW: loop points for the sound asset (GameMaker 2023.1 or newer).\n\
         /// Call once, e.g. hyperion_loop_{function}(snd_{function});\n\
         function hyperion_loop_{function}(_sound)\n{{\n\
         \x20   audio_sound_loop_start(_sound, {loop_start_seconds:.6});\n\
         \x20   audio_sound_loop_end(_sound, {loop_end_seconds:.6});\n\
         \x20   audio_sound_loop(_sound, true);\n}}\n"
    )
}

fn json_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn json_number(out: &mut String, v: f64) {
    if v.is_finite() {
        let _ = write!(out, "{v}");
    } else {
        out.push('0');
    }
}

/// The "hyperion-game-audio/1" manifest as one-line JSON (the Clip Stage game music builds on it;
/// the arrangement export saves [`manifest_text`]): title, bpm, time signature, key, the file list
/// (path, role, track, channels, sampleRate, lengthSamples, loop in samples and seconds) and the
/// `states` / `layers` / `transitions` arrays reserved for the dynamic music export.
#[must_use]
pub fn manifest_json(
    title: &str,
    bpm: f64,
    numerator: u32,
    denominator: u32,
    key: &str,
    files: &[ManifestFile],
) -> String {
    let mut o = String::from(
        "{\"format\":\"hyperion-game-audio/1\",\"generator\":\"HyperION DAW\",\"title\":",
    );
    json_string(&mut o, title);
    o.push_str(",\"bpm\":");
    json_number(&mut o, bpm);
    let _ = write!(o, ",\"timeSignature\":[{numerator},{denominator}]");
    if !key.is_empty() {
        o.push_str(",\"key\":");
        json_string(&mut o, key);
    }
    o.push_str(",\"files\":[");
    for (i, f) in files.iter().enumerate() {
        if i > 0 {
            o.push(',');
        }
        o.push_str("{\"path\":");
        json_string(&mut o, &f.path);
        o.push_str(",\"role\":");
        json_string(&mut o, f.role);
        if !f.track.is_empty() {
            o.push_str(",\"track\":");
            json_string(&mut o, &f.track);
        }
        let _ = write!(
            o,
            ",\"channels\":{},\"sampleRate\":{},\"lengthSamples\":{}",
            f.channels, f.sample_rate, f.length_samples
        );
        if let Some(l) = f.loop_region.filter(|l| l.end > l.start) {
            let rate = f64::from(f.sample_rate.max(1));
            let _ = write!(
                o,
                ",\"loop\":{{\"startSamples\":{},\"endSamples\":{},\"startSeconds\":",
                l.start, l.end
            );
            json_number(&mut o, frames_f64(l.start) / rate);
            o.push_str(",\"endSeconds\":");
            json_number(&mut o, frames_f64(l.end) / rate);
            o.push('}');
        }
        o.push('}');
    }
    o.push_str("],\"states\":[],\"layers\":[],\"transitions\":[]}");
    o
}

/// The "hyperion-game-audio/1" manifest as the legacy export saved `game_audio.json`: the same
/// content as [`manifest_json`] written by the legacy JSON writer
/// ([`hyperion_compat::json`], multi-line, CRLF, `sampleRate` and `bpm` as decimals such as
/// `48000.0`). Byte-identical to the legacy output (`legacy/manifest*.hex`).
#[must_use]
pub fn manifest_text(
    title: &str,
    bpm: f64,
    numerator: u32,
    denominator: u32,
    key: &str,
    files: &[ManifestFile],
) -> String {
    use hyperion_compat::json::{JsonLayout, to_string};
    use hyperion_compat::var::{Datum, Object};
    let int = |v: u64| Datum::from(i64::try_from(v).unwrap_or(i64::MAX));
    let mut root = Object::new();
    root.set("format", "hyperion-game-audio/1")
        .set("generator", "HyperION DAW")
        .set("title", title)
        .set("bpm", bpm)
        .set(
            "timeSignature",
            vec![
                Datum::from(i64::from(numerator)),
                Datum::from(i64::from(denominator)),
            ],
        );
    if !key.is_empty() {
        root.set("key", key);
    }
    let list: Vec<Datum> = files
        .iter()
        .map(|f| {
            let mut o = Object::new();
            o.set("path", f.path.as_str()).set("role", f.role);
            if !f.track.is_empty() {
                o.set("track", f.track.as_str());
            }
            o.set("channels", i32::from(f.channels))
                .set("sampleRate", f64::from(f.sample_rate))
                .set("lengthSamples", int(f.length_samples));
            if let Some(l) = f.loop_region.filter(|l| l.end > l.start) {
                let rate = f64::from(f.sample_rate.max(1));
                let mut lp = Object::new();
                lp.set("startSamples", int(l.start))
                    .set("endSamples", int(l.end))
                    .set("startSeconds", frames_f64(l.start) / rate)
                    .set("endSeconds", frames_f64(l.end) / rate);
                o.set("loop", lp);
            }
            Datum::from(o)
        })
        .collect();
    root.set("files", list)
        .set("states", Vec::<Datum>::new())
        .set("layers", Vec::<Datum>::new())
        .set("transitions", Vec::<Datum>::new());
    to_string(&Datum::from(root), &JsonLayout::default())
}

fn frames_f64(v: u64) -> f64 {
    // Frame counts stay far below 2^53.
    #[allow(clippy::cast_precision_loss)]
    let f = v as f64;
    f
}

/// File-name-safe version of `name`: control characters removed, the shared 1.x file-name rule
/// ([`hyperion_compat::text::legal_file_name_1x`]: Windows-reserved characters and `# , ; @ ^`
/// dropped, at most 128 characters with a short extension kept) applied, white space at the ends
/// and trailing dots/spaces trimmed; `fallback` when nothing is left.
fn legal_file_name(name: &str, fallback: &str) -> String {
    let without_controls: String = name.chars().filter(|c| !c.is_control()).collect();
    let shared = hyperion_compat::text::legal_file_name_1x(&without_controls);
    let cleaned = shared.trim().trim_end_matches(['.', ' ']);
    if cleaned.is_empty() {
        fallback.to_owned()
    } else {
        cleaned.to_owned()
    }
}

/// Today's date (UTC) as `YYYY-MM-DD`.
fn today() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

fn seconds_to_frames(seconds: f64, rate: u32) -> Result<u64, AudioFileError> {
    let f = (seconds * f64::from(rate)).round();
    if !f.is_finite() || f < 0.0 {
        return Err(AudioFileError::InvalidConfig(format!(
            "loop time {seconds} s is not a valid position"
        )));
    }
    // Non-negative and finite; fold_loop_tail bounds the value further.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let f = f as u64;
    Ok(f)
}

/// Stereo copy of `audio` (mono duplicated, extra channels dropped), as the legacy export did.
fn to_stereo(audio: &AudioView<'_>) -> AudioBuffer {
    let frames = audio.frames();
    let mut out = AudioBuffer::new(2, frames);
    out.set_frames(frames);
    if audio.num_channels() == 0 {
        return out;
    }
    for ch in 0..2 {
        let src = audio.channel(ch.min(audio.num_channels() - 1));
        out.channel_mut(ch).copy_from_slice(&src[..frames]);
    }
    out
}

struct Pack<'a> {
    folder: PathBuf,
    opts: &'a GameExportOptions,
    loop_region: LoopRegion,
    report: GamePackReport,
    manifest: Vec<ManifestFile>,
}

impl Pack<'_> {
    fn io(path: &Path, e: &std::io::Error) -> AudioFileError {
        AudioFileError::Io(format!("{}: {e}", path.display()))
    }

    /// Saves a text file with the legacy CRLF line ends.
    fn write_text(&mut self, path: PathBuf, text: &str) -> Result<(), AudioFileError> {
        self.write_bytes(path, legacy_text::crlf(text).as_bytes())
    }

    fn write_bytes(&mut self, path: PathBuf, bytes: &[u8]) -> Result<(), AudioFileError> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| Self::io(dir, &e))?;
        }
        let part = part_path(&path);
        std::fs::write(&part, bytes).map_err(|e| Self::io(&part, &e))?;
        std::fs::rename(&part, &path).map_err(|e| {
            let _ = std::fs::remove_file(&part);
            Self::io(&path, &e)
        })?;
        self.report.files.push(path);
        Ok(())
    }

    fn encode(
        &mut self,
        path: PathBuf,
        audio: &AudioBuffer,
        format: FileFormat,
        encoding: SampleEncoding,
    ) -> Result<(), AudioFileError> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| Self::io(dir, &e))?;
        }
        let mut metadata = Metadata {
            loops: vec![self.loop_region],
            ..Metadata::default()
        };
        if format == FileFormat::OggVorbis {
            metadata
                .tags
                .push(("TITLE".to_owned(), self.opts.title.clone()));
        }
        let cfg = EncoderConfig {
            format,
            sample_rate: self.opts.sample_rate,
            channels: 2,
            encoding,
            quality: (format == FileFormat::OggVorbis).then_some(GAME_OGG_QUALITY),
            dither: Dither::Tpdf,
            metadata,
        };
        let part = part_path(&path);
        let result = create_encoder(&part, &cfg, &EncoderOptions::default()).and_then(|mut enc| {
            enc.write(&audio.view())?;
            enc.finish()
        });
        if let Err(e) = result {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
        std::fs::rename(&part, &path).map_err(|e| {
            let _ = std::fs::remove_file(&part);
            Self::io(&path, &e)
        })?;
        self.report.files.push(path);
        Ok(())
    }

    /// Folds and writes one loop as WAV and/or Ogg; `rel` is the path stem relative to the pack.
    fn write_loop(
        &mut self,
        audio: &AudioView<'_>,
        rel: &str,
        role: &'static str,
        track: &str,
    ) -> Result<(), AudioFileError> {
        let looped = fold_loop_tail(
            &to_stereo(audio).view(),
            self.loop_region.start,
            self.loop_region.end,
        )?;
        let encoding = match self.opts.bit_depth {
            16 | 24 => SampleEncoding::Int {
                bits: self.opts.bit_depth,
            },
            32 => SampleEncoding::Float { bits: 32 },
            b => {
                return Err(AudioFileError::InvalidConfig(format!(
                    "game export bit depth {b} (16, 24 or 32)"
                )));
            }
        };
        let (sample_rate, loop_region) = (self.opts.sample_rate, self.loop_region);
        let entry = |path: String| ManifestFile {
            path,
            role,
            track: track.to_owned(),
            channels: 2,
            sample_rate,
            length_samples: loop_region.end,
            loop_region: Some(loop_region),
        };
        let mut entries = Vec::new();
        if self.opts.ogg {
            let ogg = format!("{rel}.ogg");
            self.encode(
                self.folder.join(&ogg),
                &looped,
                FileFormat::OggVorbis,
                SampleEncoding::Compressed,
            )?;
            if self.opts.godot {
                let rate = f64::from(self.opts.sample_rate);
                let text = godot_ogg_import(
                    frames_f64(self.loop_region.start) / rate,
                    self.opts.bpm,
                    self.opts.numerator,
                );
                self.write_text(self.folder.join(format!("{ogg}.import")), &text)?;
            }
            entries.push(entry(ogg));
        }
        if self.opts.wav {
            let wav = format!("{rel}.wav");
            self.encode(self.folder.join(&wav), &looped, FileFormat::Wav, encoding)?;
            entries.push(entry(wav));
        }
        self.manifest.extend(entries);
        Ok(())
    }
}

/// Writes a game audio pack into a new `<Title> - Game Audio` folder under `parent` (numbered
/// ` (2)`, ` (3)`, ... if taken).
///
/// `music` is the rendered mix and `stems` the rendered tracks, all at
/// [`GameExportOptions::sample_rate`] and starting at the render start, including the tail past
/// the loop end. `progress` gets 0..=1. Cancelling via `cancel` (checked between files) removes the
/// folder and returns a report with `cancelled` set.
///
/// # Errors
/// `InvalidConfig` when no format is chosen or the loop is empty/too long, `UnsupportedFormat`
/// for Ogg without the `vorbis` feature, `Io` for file errors. On error the new folder is
/// removed.
pub fn write_game_pack(
    parent: &Path,
    opts: &GameExportOptions,
    music: Option<&AudioView<'_>>,
    stems: &[GameStem<'_>],
    mut progress: impl FnMut(f64),
    cancel: &AtomicBool,
) -> Result<GamePackReport, AudioFileError> {
    hyperion_rt::no_alloc::note_blocking_call();
    let audio = opts.wav || opts.ogg;
    if !audio && !opts.vgm {
        return Err(AudioFileError::InvalidConfig(
            "choose at least one format (WAV, Ogg or VGM)".to_owned(),
        ));
    }
    let loop_region = LoopRegion {
        start: seconds_to_frames(opts.loop_start_seconds, opts.sample_rate)?,
        end: seconds_to_frames(opts.loop_end_seconds, opts.sample_rate)?,
    };
    if audio
        && (loop_region.start >= loop_region.end
            || loop_region.end > crate::loop_fold::MAX_LOOP_END_FRAMES)
    {
        return Err(AudioFileError::InvalidConfig(
            "the loop region is empty or too long".to_owned(),
        ));
    }
    let title = legal_file_name(&opts.title, "Untitled");
    let mut folder = parent.join(format!("{title} - Game Audio"));
    let mut n = 2;
    while folder.exists() {
        folder = parent.join(format!("{title} - Game Audio ({n})"));
        n += 1;
    }
    std::fs::create_dir_all(&folder).map_err(|e| Pack::io(&folder, &e))?;
    let mut pack = Pack {
        folder: folder.clone(),
        opts,
        loop_region,
        report: GamePackReport {
            folder: folder.clone(),
            ..GamePackReport::default()
        },
        manifest: Vec::new(),
    };
    match run(&mut pack, &title, music, stems, &mut progress, cancel) {
        Ok(true) => Ok(pack.report),
        Ok(false) => {
            let _ = std::fs::remove_dir_all(&folder);
            Ok(GamePackReport {
                folder,
                cancelled: true,
                ..GamePackReport::default()
            })
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&folder);
            Err(e)
        }
    }
}

/// Writes every file; `Ok(false)` when cancelled.
fn run(
    pack: &mut Pack<'_>,
    title: &str,
    music: Option<&AudioView<'_>>,
    stems: &[GameStem<'_>],
    progress: &mut impl FnMut(f64),
    cancel: &AtomicBool,
) -> Result<bool, AudioFileError> {
    let opts = pack.opts;
    let audio = opts.wav || opts.ogg;
    let steps = 2 + if audio { stems.len() } else { 0 };
    let mut done = 0_usize;
    let mut step = |progress: &mut dyn FnMut(f64)| {
        done += 1;
        // Step counts are tiny.
        #[allow(clippy::cast_precision_loss)]
        progress(done as f64 / steps as f64);
    };
    let cancelled = || cancel.load(Ordering::Relaxed);

    if audio {
        if let Some(m) = music {
            pack.write_loop(m, title, "music", "")?;
        }
        step(progress);
        let mut used: Vec<String> = Vec::new();
        for stem in stems {
            if cancelled() {
                return Ok(false);
            }
            let name = legal_file_name(stem.name, "Track");
            let mut unique = name.clone();
            let mut i = 2;
            while used.contains(&unique.to_lowercase()) {
                unique = format!("{name} {i}");
                i += 1;
            }
            used.push(unique.to_lowercase());
            pack.write_loop(&stem.audio, &format!("Stems/{unique}"), "stem", &unique)?;
            step(progress);
        }
    }
    if cancelled() {
        return Ok(false);
    }

    if opts.vgm {
        let info = vgm::Info {
            title: opts.title.clone(),
            game: opts.title.clone(),
            date: opts.vgm_date.clone().unwrap_or_else(today),
            notes: "SN76489 arrangement of the instrument tracks".to_owned(),
            ..vgm::Info::default()
        };
        let loop_start = if opts.loop_start_seconds > 0.0005 {
            opts.loop_start_seconds
        } else {
            0.0
        };
        let made = vgm::build(
            &opts.vgm_notes,
            opts.loop_end_seconds,
            Some(loop_start),
            &info,
        );
        let rel = format!("{title}.vgm");
        pack.write_bytes(pack.folder.join(&rel), &made.bytes)?;
        if opts.vgm_notes.is_empty() {
            pack.report.warnings.push(
                "VGM: the project has no MIDI notes on instrument tracks; the file is silent."
                    .to_owned(),
            );
        }
        if made.dropped_notes > 0 {
            pack.report.warnings.push(
                "VGM: some notes were cut short, the chip plays three notes at once.".to_owned(),
            );
        }
        pack.manifest.push(ManifestFile {
            path: rel,
            role: "vgm",
            track: String::new(),
            channels: 1,
            sample_rate: vgm::RATE,
            length_samples: made.total_samples,
            loop_region: (made.loop_samples > 0).then(|| LoopRegion {
                start: made.total_samples - made.loop_samples,
                end: made.total_samples,
            }),
        });
    }
    if audio && opts.unity {
        let text = unity_loop_script(pack.loop_region.start, pack.loop_region.end);
        pack.write_text(pack.folder.join("Unity").join("HyperionLoop.cs"), &text)?;
    }
    if audio && opts.game_maker {
        let mut gml = String::new();
        let mut seen: Vec<String> = Vec::new();
        for f in &pack.manifest {
            let Some(l) = f.loop_region.filter(|l| l.end > l.start) else {
                continue;
            };
            if f.role == "vgm" {
                continue;
            }
            let id = identifier(&if f.track.is_empty() {
                opts.title.clone()
            } else {
                format!("{}_{}", opts.title, f.track)
            });
            if seen.contains(&id) {
                continue; // the .wav and .ogg of one sound share the points
            }
            let rate = f64::from(f.sample_rate.max(1));
            gml.push_str(&game_maker_loop_script(
                &id,
                frames_f64(l.start) / rate,
                frames_f64(l.end) / rate,
            ));
            gml.push('\n');
            seen.push(id);
        }
        pack.write_text(
            pack.folder.join("GameMaker").join("hyperion_loops.gml"),
            &gml,
        )?;
    }
    let json = manifest_text(
        &opts.title,
        opts.bpm,
        opts.numerator,
        opts.denominator,
        &opts.key,
        &pack.manifest,
    );
    pack.write_bytes(pack.folder.join("game_audio.json"), json.as_bytes())?;
    step(progress);
    Ok(!cancelled())
}
