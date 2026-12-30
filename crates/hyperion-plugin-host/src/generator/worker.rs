//! The generator sound worker process:
//!
//! ```text
//! <exe> --generator-sound-worker [--verify-audio | --capture] --input=<abs path> --output=<abs path>
//! ```
//!
//! The input is a catalogue file ([`super::catalogue`]); the worker uses its first sound as the
//! seed and loads that plug-in at 44.1 kHz with every output bus enabled.
//! - Discovery (no mode flag): every program whose name has a role ([`super::classify`]) becomes
//!   a sound; up to [`MAX_DRUM_PREVIEWS`] drum programs get a preview `<output stem>-<index>.wav`
//!   and a drum whose preview fails is left out. The output catalogue names the plug-in even when
//!   empty, so the plug-in is not scanned again.
//! - `--capture`: the seed's saved state becomes the sound (a drum gets `<output>.wav`, rendered
//!   after a 5 s settle, or is left out); nothing found is a failure.
//! - `--verify-audio`: [`render::probe`] after a 2 s settle; when audible, the state the
//!   instrument has after playing is written to `<output>.state` (at most 64 MiB) and its SHA-256
//!   to the `AUDIO_CHECK` output. Exit code 0 means the report was written, not that the sound
//!   is audible.
//! - `--programs`: every program name (at most [`MAX_PROGRAMS`]), one per line in UTF-8, line
//!   breaks inside a name replaced by spaces; an empty file when the plug-in lists none. For the
//!   Browser's program rows of a plug-in never opened ([`crate::legacy::programs`]).
//! - `--measure`: plays every sound of the input (all of one plug-in) and writes what it sounds
//!   like to the output, a journal ([`super::measure`]).
//!
//! Exit codes: 0 on success, [`super::EXIT_FAILED`] otherwise (bad arguments, unreadable input,
//! the plug-in failed to load, nothing written). A crash ends the process; the parent handles
//! it.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hyperion_compat::{XmlStyle, XmlTag, number};
use sha2::{Digest as _, Sha256};

use super::render::{self, ProbeReport, SoundInstrument};
use super::{
    CAPTURE_FLAG, EXIT_FAILED, HostedInstrument, MEASURE_FLAG, PROGRAMS_FLAG, Sound,
    VERIFY_AUDIO_FLAG, catalogue, classify, program_trigger_note,
};

/// Most programs listed.
pub const MAX_PROGRAMS: usize = 16_384;
/// Most drum previews rendered in one discovery run.
pub const MAX_DRUM_PREVIEWS: usize = 24;
/// Largest state kept from a verification.
pub const MAX_STATE_BYTES: usize = 64 * 1024 * 1024;
/// Settle before a verification probe.
pub const VERIFY_SETTLE: Duration = Duration::from_millis(2000);
/// Settle before rendering a captured drum (saved kits load their samples late).
pub const CAPTURE_SETTLE: Duration = Duration::from_millis(5000);
/// How long the worker lets the controller settle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// Before a verification probe.
    pub verify_settle: Duration,
    /// Before rendering a captured drum.
    pub capture_settle: Duration,
}

impl Timing {
    /// The legacy worker's times.
    pub const LEGACY: Self = Self {
        verify_settle: VERIFY_SETTLE,
        capture_settle: CAPTURE_SETTLE,
    };
}

/// Least time between two writes of the progress file while programs are read.
const PROGRESS_EVERY: Duration = Duration::from_millis(200);

/// Block size the worker instantiates with (the probe's).
const INSTANCE_BLOCK: u32 = render::PROBE_BLOCK;

/// Root of the verification report.
pub const AUDIO_CHECK_TAG: &str = "AUDIO_CHECK";

/// What the worker was asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// List the plug-in's programs.
    Discover,
    /// Keep the seed's saved state.
    Capture,
    /// Probe the seed's audibility.
    VerifyAudio,
    /// Write every program name (`--programs`).
    Programs,
    /// Play every sound of the input and report how it sounds (`--measure`).
    Measure,
}

/// Parsed worker arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerArgs {
    /// Requested mode.
    pub mode: Mode,
    /// Input catalogue.
    pub input: PathBuf,
    /// Output file.
    pub output: PathBuf,
    /// Where to report how far the worker is (`--progress=<abs path>`, optional; see
    /// [`write_progress`]).
    pub progress: Option<PathBuf>,
}

/// Flag of the progress file.
pub const PROGRESS_ARG: &str = "--progress=";

/// What the worker is doing, as written to its progress file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkerStage {
    /// Loading the plug-in (this can take most of the run).
    Loading,
    /// Reading the program names (`done` of `total`).
    ReadingPrograms,
    /// Rendering a drum preview (`done` of `total` programs read so far).
    RenderingPreview,
    /// Settling before a capture or a verification probe.
    Settling,
    /// Writing the catalogue.
    Writing,
}

impl WorkerStage {
    fn key(self) -> &'static str {
        match self {
            Self::Loading => "loading",
            Self::ReadingPrograms => "programs",
            Self::RenderingPreview => "preview",
            Self::Settling => "settling",
            Self::Writing => "writing",
        }
    }

    /// Parses [`WorkerStage::key`].
    pub fn from_key(key: &str) -> Option<Self> {
        [
            Self::Loading,
            Self::ReadingPrograms,
            Self::RenderingPreview,
            Self::Settling,
            Self::Writing,
        ]
        .into_iter()
        .find(|s| s.key() == key)
    }
}

/// Writes `stage done total` to the progress file (whole: a temporary file renamed into place,
/// so a reader never sees half a line). Errors are ignored: progress is only for the eye.
pub fn write_progress(file: Option<&Path>, stage: WorkerStage, done: usize, total: usize) {
    let Some(file) = file else {
        return;
    };
    let temp = file.with_extension("progress-tmp");
    if std::fs::write(&temp, format!("{} {done} {total}", stage.key())).is_ok() {
        let _ = std::fs::rename(&temp, file);
    }
}

/// Reads a progress file written by [`write_progress`].
pub fn read_progress(file: &Path) -> Option<(WorkerStage, usize, usize)> {
    let text = std::fs::read_to_string(file).ok()?;
    let mut parts = text.split_whitespace();
    let stage = WorkerStage::from_key(parts.next()?)?;
    let done = parts.next()?.parse().ok()?;
    let total = parts.next()?.parse().ok()?;
    Some((stage, done, total))
}

impl WorkerArgs {
    /// Parses the arguments after the program name. `None` when a path is missing or relative
    /// (`--verify-audio` wins over `--capture`, like the legacy worker).
    pub fn parse<I, S>(args: I) -> Option<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut verify = false;
        let mut capture = false;
        let mut programs = false;
        let mut measure = false;
        let mut input = None;
        let mut output = None;
        let mut progress = None;
        for arg in args {
            let arg = arg.as_ref().to_string_lossy().into_owned();
            if arg == VERIFY_AUDIO_FLAG {
                verify = true;
            } else if arg == CAPTURE_FLAG {
                capture = true;
            } else if arg == PROGRAMS_FLAG {
                programs = true;
            } else if arg == MEASURE_FLAG {
                measure = true;
            } else if let Some(path) = arg.strip_prefix("--input=") {
                input = Some(PathBuf::from(path));
            } else if let Some(path) = arg.strip_prefix("--output=") {
                output = Some(PathBuf::from(path));
            } else if let Some(path) = arg.strip_prefix(PROGRESS_ARG) {
                progress = Some(PathBuf::from(path)).filter(|p| p.is_absolute());
            }
        }
        let input = input.filter(|p| p.is_absolute())?;
        let output = output.filter(|p| p.is_absolute())?;
        let mode = if verify {
            Mode::VerifyAudio
        } else if capture {
            Mode::Capture
        } else if programs {
            Mode::Programs
        } else if measure {
            Mode::Measure
        } else {
            Mode::Discover
        };
        Some(Self {
            mode,
            input,
            output,
            progress,
        })
    }
}

/// Worker entry point (the arguments after the program name, including
/// [`super::WORKER_FLAG`]). Returns the process exit code.
pub fn run_worker<I, S>(args: I) -> i32
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    crate::scan::bound::watch_parent(EXIT_FAILED);
    crate::scan::suppress_error_dialogs();
    // The plug-in is created on this thread: give it COM, as the application's main thread and
    // the other workers do.
    crate::scan::init_com();
    // This process has no UI to stall and needs program lists at once.
    crate::clap::set_blocking_preset_discovery(true);
    let Some(args) = WorkerArgs::parse(args) else {
        return EXIT_FAILED;
    };
    if args.mode == Mode::Measure {
        return super::measure::run_worker(&args.input, &args.output);
    }
    let Some(seed) = catalogue::read(&args.input).into_iter().next() else {
        return EXIT_FAILED;
    };
    write_progress(args.progress.as_deref(), WorkerStage::Loading, 0, 0);
    let Ok(mut instrument) =
        HostedInstrument::open(&seed.plugin, render::SAMPLE_RATE, INSTANCE_BLOCK)
    else {
        return EXIT_FAILED;
    };
    run_mode(&mut instrument, seed, &args, &Timing::LEGACY)
}

/// Runs one mode on an open instrument (the worker body; tests use synthetic instruments).
pub fn run_mode(
    instrument: &mut dyn SoundInstrument,
    mut seed: Sound,
    args: &WorkerArgs,
    timing: &Timing,
) -> i32 {
    let output = args.output.as_path();
    let progress = args.progress.as_deref();
    let sounds = match args.mode {
        Mode::VerifyAudio => {
            write_progress(progress, WorkerStage::Settling, 0, 0);
            return verify(instrument, &seed, output, timing.verify_settle);
        }
        Mode::Capture => {
            write_progress(progress, WorkerStage::Settling, 0, 0);
            let sounds = capture(instrument, &mut seed, output, timing.capture_settle);
            if sounds.is_empty() {
                return EXIT_FAILED;
            }
            sounds
        }
        Mode::Discover => discover(instrument, &seed, output, progress),
        Mode::Programs => return write_programs(instrument, output, progress),
        // Needs every sound of the input: `run_worker` handles it.
        Mode::Measure => return EXIT_FAILED,
    };
    write_progress(progress, WorkerStage::Writing, sounds.len(), sounds.len());
    match catalogue::write(output, &sounds, Some(&seed.plugin)) {
        Ok(()) => 0,
        Err(_) => EXIT_FAILED,
    }
}

/// Discovery: one sound per program with a role; drum programs need a preview.
fn discover(
    instrument: &mut dyn SoundInstrument,
    seed: &Sound,
    output: &Path,
    progress: Option<&Path>,
) -> Vec<Sound> {
    let stem = output
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let count = instrument.program_count().min(MAX_PROGRAMS);
    write_progress(progress, WorkerStage::ReadingPrograms, 0, count);
    let mut reported = std::time::Instant::now();
    let mut sounds = Vec::new();
    let mut previews = 0;
    for index in 0..count {
        if reported.elapsed() >= PROGRESS_EVERY {
            reported = std::time::Instant::now();
            write_progress(progress, WorkerStage::ReadingPrograms, index, count);
        }
        let name = instrument.program_name(index).trim().to_owned();
        let Some(role) = classify(&name) else {
            continue;
        };
        let mut sound = Sound::new(seed.plugin.clone(), name, role);
        sound.program = i32::try_from(index).unwrap_or(i32::MAX);
        sound.note = program_trigger_note(&sound);
        if role.is_drum() && previews < MAX_DRUM_PREVIEWS {
            write_progress(progress, WorkerStage::RenderingPreview, index, count);
            reported = std::time::Instant::now();
            let preview = output.with_file_name(format!("{stem}-{index}.wav"));
            if instrument.select_program(index).is_ok()
                && render::render_drum_file(instrument, &sound, &preview, Duration::ZERO)
            {
                sound.preview = Some(preview);
                previews += 1;
            }
        }
        if !role.is_drum() || sound.preview.is_some() {
            sounds.push(sound);
        }
    }
    sounds
}

/// `--programs`: every program name, one per line (see the module documentation).
fn write_programs(
    instrument: &mut dyn SoundInstrument,
    output: &Path,
    progress: Option<&Path>,
) -> i32 {
    let count = instrument.program_count().min(MAX_PROGRAMS);
    write_progress(progress, WorkerStage::ReadingPrograms, 0, count);
    let mut text = String::new();
    for index in 0..count {
        let name = instrument.program_name(index);
        let name: String = name
            .trim()
            .chars()
            .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
            .collect();
        text.push_str(&name);
        text.push('\n');
    }
    write_progress(progress, WorkerStage::Writing, count, count);
    match crate::legacy::known_plugins::atomic_replace_text(output, &text, false) {
        Ok(()) => 0,
        Err(_) => EXIT_FAILED,
    }
}

/// Capture: the seed's saved state as one sound.
fn capture(
    instrument: &mut dyn SoundInstrument,
    seed: &mut Sound,
    output: &Path,
    settle: Duration,
) -> Vec<Sound> {
    if seed.state.is_empty() {
        return Vec::new();
    }
    // The legacy worker ignored a refusal here; rendering restores the state again.
    let _ = instrument.load_state(&seed.state);
    if seed.role.is_drum() {
        let preview = output.with_extension("wav");
        // A failed capture must not keep an earlier preview.
        seed.preview = None;
        if render::render_drum_file(instrument, seed, &preview, settle) {
            seed.preview = Some(preview);
        }
    }
    if seed.role.is_drum() && seed.preview.is_none() {
        Vec::new()
    } else {
        vec![seed.clone()]
    }
}

/// The `.state` file next to a verification output.
pub fn state_path(output: &Path) -> PathBuf {
    output.with_extension("state")
}

/// Lower-case hexadecimal SHA-256.
pub(crate) fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Verification: probe, keep the played state, write the report.
fn verify(
    instrument: &mut dyn SoundInstrument,
    seed: &Sound,
    output: &Path,
    settle: Duration,
) -> i32 {
    let mut report = render::probe(instrument, seed, settle);
    let mut hash = None;
    if report.audible {
        // Some instruments only build their voices after real notes: keep that state.
        match render::capture_state(instrument).filter(|s| s.len() <= MAX_STATE_BYTES) {
            None => report = failed(report, "state-capture"),
            Some(state) => {
                if std::fs::write(state_path(output), &state).is_ok() {
                    hash = Some(sha256_hex(&state));
                } else {
                    report = failed(report, "state-write");
                }
            }
        }
    }
    let text = audio_check_xml(&report, hash.as_deref()).render(&XmlStyle::new());
    if let Some(parent) = output.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::write(output, text) {
        Ok(()) => 0,
        Err(_) => EXIT_FAILED,
    }
}

fn failed(mut report: ProbeReport, reason: &str) -> ProbeReport {
    report.audible = false;
    reason.clone_into(&mut report.failure);
    report
}

/// The `AUDIO_CHECK` report element.
pub fn audio_check_xml(report: &ProbeReport, state_hash: Option<&str>) -> XmlTag {
    let mut root = XmlTag::new(AUDIO_CHECK_TAG);
    root.put_attr("audible", if report.audible { "1" } else { "0" })
        .put_attr("failure", report.failure.as_str())
        .put_int_attr("lastNote", i64::from(report.last_note))
        .put_int_attr(
            "inputChannels",
            i64::try_from(report.input_channels).unwrap_or(0),
        )
        .put_int_attr(
            "outputChannels",
            i64::try_from(report.output_channels).unwrap_or(0),
        )
        .put_attr("processedFrames", report.processed_frames.to_string());
    for (note, peak) in &report.note_peaks {
        root.push_tag(XmlTag::new("NOTE"))
            .put_int_attr("midi", i64::from(*note))
            .put_attr("peak", number::printf_g6(f64::from(*peak)));
    }
    if report.audible
        && let Some(hash) = state_hash
    {
        root.put_attr("stateHash", hash);
    }
    root
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generator::Role;
    use crate::generator::render::tests::{TestHit, sound};

    const FAST: Timing = Timing {
        verify_settle: Duration::ZERO,
        capture_settle: Duration::ZERO,
    };

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("hyperion-generator-worker")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn args(mode: Mode, dir: &Path, output: &str) -> WorkerArgs {
        WorkerArgs {
            mode,
            input: dir.join("input.xml"),
            output: dir.join(output),
            progress: None,
        }
    }

    #[test]
    fn progress_files_round_trip_and_are_optional() {
        let dir = scratch("progress");
        let file = dir.join("run.progress");
        write_progress(Some(&file), WorkerStage::ReadingPrograms, 12, 128);
        assert_eq!(
            read_progress(&file),
            Some((WorkerStage::ReadingPrograms, 12, 128))
        );
        write_progress(Some(&file), WorkerStage::Writing, 3, 3);
        assert_eq!(read_progress(&file), Some((WorkerStage::Writing, 3, 3)));
        write_progress(None, WorkerStage::Loading, 0, 0);
        assert_eq!(read_progress(&dir.join("none.progress")), None);
        let flag = format!("{PROGRESS_ARG}{}", file.display());
        let input = format!("--input={}", dir.join("in.xml").display());
        let output = format!("--output={}", dir.join("out.xml").display());
        let parsed = WorkerArgs::parse([input.as_str(), output.as_str(), flag.as_str()]).unwrap();
        assert_eq!(parsed.progress, Some(file));
        let relative = WorkerArgs::parse([input.as_str(), output.as_str(), "--progress=p"]);
        assert_eq!(relative.unwrap().progress, None);
    }

    #[test]
    fn arguments_need_absolute_paths() {
        let abs = std::env::temp_dir();
        let input = format!("--input={}", abs.join("in.xml").display());
        let output = format!("--output={}", abs.join("out.xml").display());
        let parsed = WorkerArgs::parse([
            super::super::WORKER_FLAG,
            "--capture",
            "--verify-audio",
            &input,
            &output,
        ])
        .unwrap();
        assert_eq!(parsed.mode, Mode::VerifyAudio);
        assert_eq!(
            WorkerArgs::parse([input.as_str(), output.as_str()])
                .unwrap()
                .mode,
            Mode::Discover
        );
        assert!(WorkerArgs::parse(["--input=in.xml", output.as_str()]).is_none());
        assert!(WorkerArgs::parse([input.as_str()]).is_none());
        assert_eq!(run_worker(["--generator-sound-worker"]), EXIT_FAILED);
        let missing = format!("--input={}", abs.join("no-such-catalogue.xml").display());
        assert_eq!(run_worker([missing.as_str(), output.as_str()]), EXIT_FAILED);
    }

    /// `--measure` picks its mode; the journal path is its output.
    #[test]
    fn measure_flag_picks_its_mode() {
        let dir = scratch("measure");
        let input = format!("--input={}", dir.join("missing.xml").display());
        let output = format!("--output={}", dir.join("journal.txt").display());
        let parsed =
            WorkerArgs::parse([super::super::WORKER_FLAG, "--measure", &input, &output]).unwrap();
        assert_eq!(parsed.mode, Mode::Measure);
    }

    /// `--programs`: every name, one per line, line breaks inside a name turned into spaces;
    /// a plug-in without programs writes an empty file.
    #[test]
    fn programs_mode_writes_every_name() {
        let dir = scratch("programs");
        let input = format!("--input={}", dir.join("in.xml").display());
        let output = format!("--output={}", dir.join("names.txt").display());
        let parsed =
            WorkerArgs::parse([super::super::WORKER_FLAG, "--programs", &input, &output]).unwrap();
        assert_eq!(parsed.mode, Mode::Programs);
        let mut hit = TestHit::new();
        hit.programs = vec![" Init ".into(), "Two\r\nLines".into(), "Strange".into()];
        let seed = sound("Programs", Role::Lead, 0);
        assert_eq!(run_mode(&mut hit, seed.clone(), &parsed, &FAST), 0);
        assert_eq!(
            std::fs::read_to_string(dir.join("names.txt")).unwrap(),
            "Init\nTwo  Lines\nStrange\n"
        );
        hit.programs.clear();
        assert_eq!(run_mode(&mut hit, seed, &parsed, &FAST), 0);
        assert_eq!(std::fs::read_to_string(dir.join("names.txt")).unwrap(), "");
    }

    #[test]
    fn discovery_keeps_named_programs_and_drum_previews() {
        let dir = scratch("discover");
        let mut hit = TestHit::new();
        hit.programs = vec![
            "Init".into(),
            "Kick Hard".into(),
            "Deep Bass".into(),
            "Snare Silent".into(),
            "Strange".into(),
        ];
        let seed = sound("Discovery", Role::Lead, 0);
        // The fourth program is silent: its drum is left out.
        struct Silent<'a>(&'a mut TestHit);
        impl SoundInstrument for Silent<'_> {
            fn program_count(&self) -> usize {
                self.0.program_count()
            }
            fn program_name(&self, i: usize) -> String {
                self.0.program_name(i)
            }
            fn select_program(&mut self, i: usize) -> Result<(), String> {
                self.0.silent = i == 3;
                self.0.select_program(i)
            }
            fn load_state(&mut self, s: &[u8]) -> Result<(), String> {
                self.0.load_state(s)
            }
            fn save_state(&mut self) -> Result<Vec<u8>, String> {
                self.0.save_state()
            }
            fn accepts_notes(&self) -> bool {
                true
            }
            fn input_channels(&self) -> usize {
                0
            }
            fn output_channels(&self) -> usize {
                2
            }
            fn prepare(&mut self, r: f64, b: u32) -> Result<(), String> {
                self.0.prepare(r, b)
            }
            fn process(
                &mut self,
                f: u32,
                e: &[hyperion_core::Event],
                t: &hyperion_core::TransportInfo,
            ) -> Result<(), String> {
                self.0.process(f, e, t)
            }
            fn output(&self, c: usize) -> &[f32] {
                self.0.output(c)
            }
            fn release(&mut self) {
                self.0.release();
            }
        }
        let args = args(Mode::Discover, &dir, "programs-ab.xml");
        assert_eq!(
            run_mode(&mut Silent(&mut hit), seed.clone(), &args, &FAST),
            0
        );
        let sounds = catalogue::read(&args.output);
        let names: Vec<_> = sounds
            .iter()
            .map(|s| (s.name.as_str(), s.role, s.program))
            .collect();
        assert_eq!(
            names,
            [("Kick Hard", Role::Kick, 1), ("Deep Bass", Role::Bass, 2)]
        );
        assert_eq!(sounds[0].preview, Some(dir.join("programs-ab-1.wav")));
        assert!(dir.join("programs-ab-1.wav").is_file());
        assert!(!dir.join("programs-ab-3.wav").exists());
        assert!(catalogue::matches_plugin(&args.output, &seed.plugin));

        // No programs: an empty catalogue that still names the plug-in.
        hit.programs.clear();
        let empty = WorkerArgs {
            output: dir.join("programs-empty.xml"),
            ..args
        };
        assert_eq!(run_mode(&mut hit, seed.clone(), &empty, &FAST), 0);
        assert!(catalogue::read(&empty.output).is_empty());
        assert!(catalogue::matches_plugin(&empty.output, &seed.plugin));
    }

    #[test]
    fn capture_keeps_a_saved_state_and_renders_drums() {
        let dir = scratch("capture");
        let mut hit = TestHit::new();
        let mut kit = sound("My Kick", Role::Kick, -1);
        kit.state = vec![4, 5];
        let args = args(Mode::Capture, &dir, "saved-1.xml");
        assert_eq!(run_mode(&mut hit, kit.clone(), &args, &FAST), 0);
        let sounds = catalogue::read(&args.output);
        assert_eq!(sounds.len(), 1);
        assert_eq!(sounds[0].state, [4, 5]);
        assert_eq!(sounds[0].preview, Some(dir.join("saved-1.wav")));

        let mut pad = sound("My Pad", Role::Pad, -1);
        pad.state = vec![6];
        let pad_args = WorkerArgs {
            output: dir.join("saved-2.xml"),
            ..args.clone()
        };
        assert_eq!(run_mode(&mut hit, pad, &pad_args, &FAST), 0);
        assert!(!dir.join("saved-2.wav").exists(), "no preview for a pad");

        let empty = sound("Nothing", Role::Pad, 0);
        let none_args = WorkerArgs {
            output: dir.join("saved-3.xml"),
            ..args
        };
        assert_eq!(
            run_mode(&mut hit, empty, &none_args, &FAST),
            EXIT_FAILED,
            "no state"
        );
        assert!(!none_args.output.exists());
    }

    #[test]
    fn verification_reports_and_keeps_the_played_state() {
        let dir = scratch("verify");
        let mut hit = TestHit::new();
        hit.state = vec![9, 9, 9];
        let lead = sound("Deep Bass", Role::Bass, 2);
        let args = args(Mode::VerifyAudio, &dir, "check-output.xml");
        assert_eq!(run_mode(&mut hit, lead.clone(), &args, &FAST), 0);
        let report = XmlTag::parse(&std::fs::read_to_string(&args.output).unwrap()).unwrap();
        assert!(report.is_named(AUDIO_CHECK_TAG));
        assert!(report.attr_flag("audible", false));
        assert_eq!(report.attr_or_empty("failure"), "");
        assert_eq!(report.attr_int("lastNote", 0), 36);
        assert_eq!(report.attr_int("outputChannels", 0), 2);
        assert_eq!(report.tags().count(), 1);
        let state = std::fs::read(state_path(&args.output)).unwrap();
        assert_eq!(state, [9, 9, 9]);
        assert_eq!(report.attr_or_empty("stateHash"), sha256_hex(&state));
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        hit.silent = true;
        let silent = WorkerArgs {
            output: dir.join("silent-output.xml"),
            ..args.clone()
        };
        assert_eq!(
            run_mode(&mut hit, lead.clone(), &silent, &FAST),
            0,
            "a report was written"
        );
        let report = XmlTag::parse(&std::fs::read_to_string(&silent.output).unwrap()).unwrap();
        assert!(!report.attr_flag("audible", true));
        assert_eq!(report.attr_or_empty("failure"), "inaudible-preset");
        assert!(!report.has_attr("stateHash"));
        assert!(!state_path(&silent.output).exists());

        hit.silent = false;
        hit.state.clear();
        let unsaved = WorkerArgs {
            output: dir.join("unsaved-output.xml"),
            ..args
        };
        assert_eq!(run_mode(&mut hit, lead, &unsaved, &FAST), 0);
        let report = XmlTag::parse(&std::fs::read_to_string(&unsaved.output).unwrap()).unwrap();
        assert_eq!(report.attr_or_empty("failure"), "state-capture");
    }
}
