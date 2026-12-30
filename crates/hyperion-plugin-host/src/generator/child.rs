//! The application side of the generator sound worker: starting the worker with its deadline,
//! reading what it wrote and
//! caching verification results.
//!
//! These calls block for up to a minute; run them on a background thread, never the UI or audio
//! thread. `cancelled` is polled while the worker runs and kills it.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use hyperion_compat::{XmlStyle, XmlTag};
use sha2::{Digest as _, Sha256};

use super::worker::{
    AUDIO_CHECK_TAG, MAX_STATE_BYTES, PROGRESS_ARG, WorkerStage, read_progress, sha256_hex,
    state_path,
};
use super::{CAPTURE_FLAG, Sound, VERIFY_AUDIO_FLAG, WORKER_FLAG, catalogue};
use crate::legacy::known_plugins::{atomic_replace_data, atomic_replace_text};
use crate::legacy::millis_since_epoch;

/// Deadline of a discovery or capture worker.
pub const CATALOGUE_TIMEOUT: Duration = Duration::from_secs(60);
/// Deadline of a verification worker.
pub const VERIFY_TIMEOUT: Duration = Duration::from_secs(45);
/// How often a discovery or capture worker is polled.
const CATALOGUE_POLL: Duration = Duration::from_millis(25);
/// How often a verification worker is polled.
const VERIFY_POLL: Duration = Duration::from_millis(20);
/// An audible result is trusted for an hour.
pub const AUDIBLE_FOR: Duration = Duration::from_secs(3600);
/// A silent result is retried after five minutes (a library may just have been installed).
pub const SILENT_FOR: Duration = Duration::from_secs(300);
/// Folder of the verification cache inside the catalogue folder.
pub const VERIFICATION_FOLDER: &str = "AudioVerification";

/// How a worker run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildExit {
    /// The worker could not be started.
    NotStarted,
    /// The worker exited with this code (`None`: ended by a signal).
    Exited(Option<i32>),
    /// The deadline passed; the worker was killed.
    TimedOut,
    /// `cancelled` returned true; the worker was killed.
    Cancelled,
}

/// Starts `worker` with `args` (no console output) and waits for it, polling `cancelled`.
pub fn run_child(
    worker: &Path,
    args: &[OsString],
    timeout: Duration,
    poll: Duration,
    cancelled: &dyn Fn() -> bool,
) -> ChildExit {
    run_child_ticking(worker, args, timeout, poll, cancelled, &|_| {})
}

/// [`run_child`] that calls `tick` with the time since the start about every
/// [`crate::scan::HEARTBEAT`] while the worker runs.
pub fn run_child_ticking(
    worker: &Path,
    args: &[OsString],
    timeout: Duration,
    poll: Duration,
    cancelled: &dyn Fn() -> bool,
    tick: &dyn Fn(Duration),
) -> ChildExit {
    let Some(mut child) = start(worker, args) else {
        return ChildExit::NotStarted;
    };
    let begun = Instant::now();
    let deadline = begun + timeout;
    let mut last_tick = begun;
    loop {
        if last_tick.elapsed() >= crate::scan::HEARTBEAT {
            last_tick = Instant::now();
            tick(begun.elapsed());
        }
        match child.try_wait() {
            Ok(Some(status)) => return ChildExit::Exited(status.code()),
            Ok(None) => {}
            Err(_) => {
                kill(&mut child);
                return ChildExit::Exited(None);
            }
        }
        if cancelled() {
            kill(&mut child);
            return ChildExit::Cancelled;
        }
        if Instant::now() >= deadline {
            kill(&mut child);
            return ChildExit::TimedOut;
        }
        std::thread::sleep(poll);
    }
}

/// Starts `worker` with `args` and no console; it ends with this process.
fn start(worker: &Path, args: &[OsString]) -> Option<Child> {
    let mut command = Command::new(worker);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // The worker may be a console program: without CREATE_NO_WINDOW it opens a console
    // window of its own when the application has none. Pipes and the job are unaffected.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let child = command.spawn().ok()?;
    // It ends with this process, however that ends.
    crate::scan::bound::bind_to_host(&child);
    Some(child)
}

fn kill(child: &mut Child) {
    crate::scan::kill_and_reap(child);
}

pub(super) fn path_arg(flag: &str, path: &Path) -> OsString {
    let mut arg = OsString::from(flag);
    arg.push(path.as_os_str());
    arg
}

/// Runs a discovery (or, with `capture`, a capture) worker on the catalogue file `input` and
/// reports whether it exited with 0 and wrote `output`. No retries.
pub fn run_catalogue_child(
    worker: &Path,
    input: &Path,
    output: &Path,
    capture: bool,
    cancelled: &dyn Fn() -> bool,
) -> bool {
    let mut args = vec![
        OsString::from(WORKER_FLAG),
        path_arg("--input=", input),
        path_arg("--output=", output),
    ];
    if capture {
        args.push(OsString::from(CAPTURE_FLAG));
    }
    let exit = run_child(worker, &args, CATALOGUE_TIMEOUT, CATALOGUE_POLL, cancelled);
    exit == ChildExit::Exited(Some(0)) && output.is_file()
}

/// What a discovery or capture worker is doing, for a progress row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SoundProgress {
    /// The worker's stage; `None` until the worker has started and said so.
    pub stage: Option<WorkerStage>,
    /// Programs read so far (reading programs, rendering previews).
    pub done: usize,
    /// Programs listed (0 until known).
    pub total: usize,
    /// Time since the worker was started.
    pub elapsed: Duration,
    /// The worker's deadline ([`CATALOGUE_TIMEOUT`]).
    pub limit: Duration,
}

impl SoundProgress {
    /// Share of this plug-in that is done, 0 to 1: loading counts as the first tenth, the
    /// programs the rest (rough, but it moves).
    pub fn fraction(&self) -> f64 {
        #[allow(
            clippy::cast_precision_loss,
            reason = "progress bar value; counts are small"
        )]
        let read = if self.total == 0 {
            0.0
        } else {
            self.done as f64 / self.total as f64
        };
        match self.stage {
            None | Some(WorkerStage::Loading | WorkerStage::Settling) => 0.0,
            Some(WorkerStage::ReadingPrograms | WorkerStage::RenderingPreview) => {
                0.1 + 0.85 * read.min(1.0)
            }
            Some(WorkerStage::Writing) => 0.95,
        }
    }

    /// A short English text: "loading the plug-in (12 s)", "reading program 40 of 128 (3 s)",
    /// "rendering a drum preview", "writing the sound list".
    pub fn label(&self) -> String {
        let step = match self.stage {
            None => "starting the sound worker".to_owned(),
            Some(WorkerStage::Loading) => "loading the plug-in".to_owned(),
            Some(WorkerStage::Settling) => "letting the plug-in settle".to_owned(),
            Some(WorkerStage::ReadingPrograms) if self.total > 0 => format!(
                "reading program {} of {}",
                (self.done + 1).min(self.total),
                self.total
            ),
            Some(WorkerStage::ReadingPrograms) => "reading the programs".to_owned(),
            Some(WorkerStage::RenderingPreview) => "rendering a drum preview".to_owned(),
            Some(WorkerStage::Writing) => "writing the sound list".to_owned(),
        };
        format!(
            "{step} ({} s of at most {} s)",
            self.elapsed.as_secs(),
            self.limit.as_secs()
        )
    }
}

/// [`run_catalogue_child`] that reports the worker's progress to `on_progress` once at the
/// start and about every [`crate::scan::HEARTBEAT`] after it.
pub fn run_catalogue_child_watched(
    worker: &Path,
    input: &Path,
    output: &Path,
    capture: bool,
    cancelled: &dyn Fn() -> bool,
    on_progress: &dyn Fn(&SoundProgress),
) -> bool {
    let progress_file = input.with_extension("progress");
    let _cleanup = Cleanup(vec![
        progress_file.clone(),
        progress_file.with_extension("progress-tmp"),
    ]);
    let mut args = vec![
        OsString::from(WORKER_FLAG),
        path_arg("--input=", input),
        path_arg("--output=", output),
        path_arg(PROGRESS_ARG, &progress_file),
    ];
    if capture {
        args.push(OsString::from(CAPTURE_FLAG));
    }
    let report = |elapsed: Duration| {
        let (stage, done, total) = match read_progress(&progress_file) {
            Some((stage, done, total)) => (Some(stage), done, total),
            None => (None, 0, 0),
        };
        on_progress(&SoundProgress {
            stage,
            done,
            total,
            elapsed,
            limit: CATALOGUE_TIMEOUT,
        });
    };
    report(Duration::ZERO);
    let exit = run_child_ticking(
        worker,
        &args,
        CATALOGUE_TIMEOUT,
        CATALOGUE_POLL,
        cancelled,
        &report,
    );
    exit == ChildExit::Exited(Some(0)) && output.is_file()
}

/// Outcome of [`discover`] and [`capture`].
#[derive(Debug, Clone, PartialEq)]
pub enum CatalogueRun {
    /// The existing catalogue is up to date (discovery without `rescan`).
    UpToDate(Vec<Sound>),
    /// The worker wrote the catalogue.
    Written(Vec<Sound>),
    /// The worker failed, crashed, timed out or was cancelled.
    Failed,
}

impl CatalogueRun {
    /// The sounds found (empty when failed).
    pub fn sounds(&self) -> &[Sound] {
        match self {
            Self::UpToDate(s) | Self::Written(s) => s,
            Self::Failed => &[],
        }
    }
}

/// A file name nobody else uses (legacy: a UUID).
pub fn unique_stem() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut hasher = Sha256::new();
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    hasher.update(nanos.to_le_bytes());
    hasher.finalize()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Scans `plugin`'s programs into `<folder>/programs-<hash>.xml`. Without `rescan` an
/// up-to-date catalogue whose drum previews all exist is kept. `temp_dir` holds the worker's
/// input file (legacy: the system temp folder).
pub fn discover(
    worker: &Path,
    plugin: &crate::legacy::CatalogueEntry,
    folder: &Path,
    temp_dir: &Path,
    rescan: bool,
    cancelled: &dyn Fn() -> bool,
) -> CatalogueRun {
    discover_watched(worker, plugin, folder, temp_dir, rescan, cancelled, &|_| {})
}

/// [`discover`] that reports the worker's progress (see [`run_catalogue_child_watched`]); an
/// up-to-date catalogue answers without a worker and without a call.
pub fn discover_watched(
    worker: &Path,
    plugin: &crate::legacy::CatalogueEntry,
    folder: &Path,
    temp_dir: &Path,
    rescan: bool,
    cancelled: &dyn Fn() -> bool,
    on_progress: &dyn Fn(&SoundProgress),
) -> CatalogueRun {
    let output = folder.join(catalogue::discovery_file_name(plugin));
    if !rescan && catalogue::matches_plugin(&output, plugin) {
        let found = catalogue::read(&output);
        let previews_present = found
            .iter()
            .all(|s| !s.role.is_drum() || s.preview.as_deref().is_some_and(Path::is_file));
        if previews_present {
            return CatalogueRun::UpToDate(found);
        }
    }
    let seed = Sound::discovery_seed(plugin.clone());
    run_with_input(
        worker,
        &seed,
        &output,
        temp_dir,
        false,
        cancelled,
        on_progress,
    )
}

/// Keeps `sound` (with its complete state) as `<folder>/saved-<id>.xml` (and a drum preview).
pub fn capture(
    worker: &Path,
    sound: &Sound,
    folder: &Path,
    temp_dir: &Path,
    cancelled: &dyn Fn() -> bool,
) -> CatalogueRun {
    let output = folder.join(format!("saved-{}.xml", unique_stem()));
    run_with_input(worker, sound, &output, temp_dir, true, cancelled, &|_| {})
}

fn run_with_input(
    worker: &Path,
    seed: &Sound,
    output: &Path,
    temp_dir: &Path,
    capture: bool,
    cancelled: &dyn Fn() -> bool,
    on_progress: &dyn Fn(&SoundProgress),
) -> CatalogueRun {
    let input = temp_dir.join(format!("hyperion-generator-{}.xml", unique_stem()));
    let _cleanup = Cleanup(vec![input.clone()]);
    if catalogue::write(&input, core::slice::from_ref(seed), None).is_err() {
        return CatalogueRun::Failed;
    }
    if run_catalogue_child_watched(worker, &input, output, capture, cancelled, on_progress) {
        CatalogueRun::Written(catalogue::read(output))
    } else {
        CatalogueRun::Failed
    }
}

/// Deletes its files when dropped.
pub(super) struct Cleanup(pub(super) Vec<PathBuf>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The verification cache key: SHA-256 of the sound's identity (plug-in build, program, name,
/// note, channel, state, audition notes) and of every catalogue file's name, size and time, so
/// refreshing the catalogue also refreshes the results.
pub fn verification_key(sound: &Sound, catalogue_folder: &Path) -> String {
    let mut data = Vec::new();
    let mut text = |s: &str| data.extend_from_slice(s.as_bytes());
    text("audible-v6-channel|");
    text(&sound.audition_channel.to_string());
    text(&sound.plugin.slot_identifier());
    text(&sound.plugin.version);
    text(&sound.plugin.file_time_ms.to_string());
    text(&sound.program.to_string());
    text(&sound.name);
    text(&sound.note.to_string());
    data.extend_from_slice(&sound.state);
    for note in &sound.audition_notes {
        data.extend_from_slice(format!(":{note}").as_bytes());
    }
    let mut catalogues: Vec<PathBuf> = std::fs::read_dir(catalogue_folder)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("xml"))
                })
                .collect()
        })
        .unwrap_or_default();
    catalogues.sort();
    for path in catalogues {
        let meta = std::fs::metadata(&path).ok();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        data.extend_from_slice(name.as_bytes());
        data.extend_from_slice(
            meta.as_ref()
                .map_or(0, std::fs::Metadata::len)
                .to_string()
                .as_bytes(),
        );
        let modified = meta
            .and_then(|m| m.modified().ok())
            .map_or(0, millis_since_epoch);
        data.extend_from_slice(modified.to_string().as_bytes());
    }
    sha256_hex(&data)
}

/// Result of [`verify_in_child`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verification {
    /// The sound is audible; the sound's state is now the state it had after playing.
    pub audible: bool,
    /// Why not (worker failure names, `worker-exit-<code>`); empty when audible or cached.
    pub failure: String,
    /// The note the worker played last (`-1` unknown). With `inaudible-required-register` the
    /// generator records the register as missing for this sound.
    pub last_note: i32,
    /// Answered from the cache without starting the worker.
    pub cached: bool,
    /// The worker was cancelled; nothing was recorded.
    pub cancelled: bool,
}

/// Checks in a worker whether `sound` is audible (the verification cache in
/// `<catalogue_folder>/AudioVerification` answers first). When audible, `sound.state` becomes
/// the state the instrument had after playing (from the worker, checked against its SHA-256).
/// Audible results are cached for an hour, silent ones for five minutes; a timed-out worker's
/// partial report still counts.
pub fn verify_in_child(
    worker: &Path,
    sound: &mut Sound,
    catalogue_folder: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Verification {
    let mut result = Verification {
        audible: false,
        failure: String::new(),
        last_note: -1,
        cached: false,
        cancelled: false,
    };
    let directory = catalogue_folder.join(VERIFICATION_FOLDER);
    if std::fs::create_dir_all(&directory).is_err() {
        "cache-unavailable".clone_into(&mut result.failure);
        return result;
    }
    let key = verification_key(sound, catalogue_folder);
    let status_file = directory.join(format!("{key}.xml"));
    let state_file = state_path(&status_file);
    if let Some(status) = read_xml(&status_file).filter(|s| s.is_named(AUDIO_CHECK_TAG)) {
        let audible = status.attr_flag("audible", false);
        let age = now_ms().saturating_sub(leading_i64(status.attr_or_empty("time")));
        let limit = if audible { AUDIBLE_FOR } else { SILENT_FOR };
        if (0..duration_ms(limit)).contains(&age) {
            if !audible {
                result.cached = true;
                result.failure = status.attr_or_empty("failure").to_owned();
                result.last_note = status.attr_int("lastNote", -1);
                return result;
            }
            if let Some(state) = read_verified_state(&status, &state_file) {
                sound.state = state;
                result.audible = true;
                result.cached = true;
                return result;
            }
        }
    }

    let stem = unique_stem();
    let input = directory.join(format!("{stem}-input.xml"));
    let output = directory.join(format!("{stem}-output.xml"));
    let output_state = state_path(&output);
    let _cleanup = Cleanup(vec![input.clone(), output.clone(), output_state.clone()]);
    if catalogue::write(&input, core::slice::from_ref(sound), None).is_err() {
        "input-write".clone_into(&mut result.failure);
        return result;
    }
    let args = [
        OsString::from(WORKER_FLAG),
        OsString::from(VERIFY_AUDIO_FLAG),
        path_arg("--input=", &input),
        path_arg("--output=", &output),
    ];
    let exit = run_child(worker, &args, VERIFY_TIMEOUT, VERIFY_POLL, cancelled);
    if exit == ChildExit::Cancelled || cancelled() {
        result.cancelled = true;
        return result;
    }
    let report = read_xml(&output).filter(|r| r.is_named(AUDIO_CHECK_TAG));
    let verified_state = report
        .as_ref()
        .filter(|r| exit == ChildExit::Exited(Some(0)) && r.attr_flag("audible", false))
        .and_then(|r| read_verified_state(r, &output_state));
    result.audible = verified_state.is_some();

    let mut status = XmlTag::new(AUDIO_CHECK_TAG);
    status.put_attr("audible", if result.audible { "1" } else { "0" });
    if let Some(report) = &report {
        result.failure = report.attr_or_empty("failure").to_owned();
        result.last_note = report.attr_int("lastNote", -1);
        status
            .put_attr("failure", result.failure.as_str())
            .put_int_attr("lastNote", i64::from(result.last_note))
            .put_attr("processedFrames", report.attr_or_empty("processedFrames"));
    }
    if result.audible {
        result.failure.clear();
    } else if result.failure.is_empty() {
        result.failure = match exit {
            ChildExit::Exited(Some(code)) => format!("worker-exit-{code}"),
            ChildExit::TimedOut => "worker-timeout".to_owned(),
            _ => "worker-exit-unknown".to_owned(),
        };
        status.put_attr("failure", result.failure.as_str());
    }
    status.put_attr("time", now_ms().to_string());
    if let (Some(state), Some(report)) = (verified_state, &report) {
        status.put_attr("stateHash", report.attr_or_empty("stateHash"));
        let _ = atomic_replace_data(&state_file, &state, false);
        sound.state = state;
    }
    let _ = atomic_replace_text(&status_file, &status.render(&XmlStyle::new()), false);
    result
}

fn read_xml(path: &Path) -> Option<XmlTag> {
    XmlTag::parse(&std::fs::read_to_string(path).ok()?).ok()
}

/// The `.state` file of a report when its size is in range and its SHA-256 matches.
fn read_verified_state(report: &XmlTag, file: &Path) -> Option<Vec<u8>> {
    let len = std::fs::metadata(file).ok()?.len();
    if len == 0 || len > MAX_STATE_BYTES as u64 {
        return None;
    }
    let state = std::fs::read(file).ok()?;
    (!state.is_empty()
        && state.len() <= MAX_STATE_BYTES
        && sha256_hex(&state) == report.attr_or_empty("stateHash"))
    .then_some(state)
}

fn now_ms() -> i64 {
    millis_since_epoch(SystemTime::now())
}

fn duration_ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

/// Leading decimal integer of `text` (how 1.x read whole numbers from attribute text): `0` without digits.
fn leading_i64(text: &str) -> i64 {
    let trimmed = text.trim_start();
    let (negative, digits) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let value = digits
        .chars()
        .take_while(char::is_ascii_digit)
        .fold(0i64, |v, c| {
            v.saturating_mul(10)
                .saturating_add(i64::from(c.to_digit(10).unwrap_or(0)))
        });
    if negative { -value } else { value }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generator::Role;
    use crate::legacy::CatalogueEntry;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("hyperion-generator-child")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn lead() -> Sound {
        let plugin = CatalogueEntry {
            name: "Synth".into(),
            format: "VST3".into(),
            instrument: true,
            ..CatalogueEntry::default()
        };
        let mut sound = Sound::new(plugin, "Lead One", Role::Lead);
        sound.program = 3;
        sound
    }

    /// The worker does not outlive the application.
    #[cfg(windows)]
    #[test]
    fn a_worker_is_tied_to_this_process() {
        let args = ["-n", "3", "127.0.0.1"].map(OsString::from);
        let mut child = start(Path::new("ping"), &args).expect("start a process");
        let bound = crate::scan::bound::is_bound(&child);
        kill(&mut child);
        assert!(bound);
    }

    #[test]
    fn stems_are_unique() {
        let a = unique_stem();
        assert_eq!(a.len(), 32);
        assert_ne!(a, unique_stem());
    }

    #[test]
    fn the_key_follows_the_sound_and_the_catalogue() {
        let dir = scratch("key");
        let sound = lead();
        let key = verification_key(&sound, &dir);
        assert_eq!(key.len(), 64);
        assert_eq!(key, verification_key(&sound, &dir), "stable");
        let mut other = sound.clone();
        other.audition_notes = vec![40];
        assert_ne!(key, verification_key(&other, &dir));
        other = sound.clone();
        other.state = vec![1];
        assert_ne!(key, verification_key(&other, &dir));
        std::fs::write(dir.join("programs-1.xml"), "<GENERATOR_SOUNDS/>").unwrap();
        std::fs::write(dir.join("notes.txt"), "x").unwrap();
        let refreshed = verification_key(&sound, &dir);
        assert_ne!(key, refreshed, "a catalogue file changes it");
        std::fs::write(dir.join("other.txt"), "y").unwrap();
        assert_eq!(
            refreshed,
            verification_key(&sound, &dir),
            "only catalogue files count"
        );
    }

    #[test]
    fn cached_results_answer_without_a_worker() {
        let dir = scratch("cache");
        let missing_worker = dir.join("no-worker.exe");
        let mut sound = lead();
        let key = verification_key(&sound, &dir);
        let cache = dir.join(VERIFICATION_FOLDER);
        std::fs::create_dir_all(&cache).unwrap();

        // A fresh silent result.
        let status = format!(
            "<AUDIO_CHECK audible=\"0\" failure=\"inaudible-preset\" lastNote=\"72\" time=\"{}\"/>",
            now_ms() - 1000
        );
        std::fs::write(cache.join(format!("{key}.xml")), &status).unwrap();
        let result = verify_in_child(&missing_worker, &mut sound, &dir, &|| false);
        assert!(result.cached && !result.audible);
        assert_eq!(result.failure, "inaudible-preset");
        assert_eq!(result.last_note, 72);

        // An audible result brings its warmed state, checked by hash.
        let warmed = vec![5u8, 6, 7];
        std::fs::write(cache.join(format!("{key}.state")), &warmed).unwrap();
        let status = format!(
            "<AUDIO_CHECK audible=\"1\" stateHash=\"{}\" time=\"{}\"/>",
            sha256_hex(&warmed),
            now_ms()
        );
        std::fs::write(cache.join(format!("{key}.xml")), &status).unwrap();
        let result = verify_in_child(&missing_worker, &mut sound, &dir, &|| false);
        assert!(result.cached && result.audible, "{result:?}");
        assert_eq!(sound.state, warmed);

        // Stale results and a broken hash start the worker (which is missing here).
        let mut fresh = lead();
        let key = verification_key(&fresh, &dir);
        let stale = format!(
            "<AUDIO_CHECK audible=\"0\" time=\"{}\"/>",
            now_ms() - duration_ms(SILENT_FOR) - 1
        );
        std::fs::write(cache.join(format!("{key}.xml")), stale).unwrap();
        let result = verify_in_child(&missing_worker, &mut fresh, &dir, &|| false);
        assert!(!result.cached && !result.audible);
        assert_eq!(result.failure, "worker-exit-unknown");
        // The failure is recorded for five minutes.
        let again = verify_in_child(&missing_worker, &mut fresh, &dir, &|| false);
        assert!(again.cached);
        // A time out of any range is a stale result, not a sum that overflows.
        for time in [i64::MIN, i64::MAX] {
            let far = format!("<AUDIO_CHECK audible=\"0\" failure=\"far\" time=\"{time}\"/>");
            std::fs::write(cache.join(format!("{key}.xml")), far).unwrap();
            let result = verify_in_child(&missing_worker, &mut fresh, &dir, &|| false);
            assert!(!result.cached, "{time}: {result:?}");
        }
        let leftovers = std::fs::read_dir(&cache)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains("-input"))
            .count();
        assert_eq!(leftovers, 0, "temporary files are removed");
    }

    #[test]
    fn large_int_values_read_like_1x() {
        assert_eq!(leading_i64(" 1700000000123abc"), 1_700_000_000_123);
        assert_eq!(leading_i64("-5"), -5);
        assert_eq!(leading_i64("x"), 0);
    }
}
