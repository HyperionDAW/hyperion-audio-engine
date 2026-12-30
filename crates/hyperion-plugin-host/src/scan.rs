//! Out-of-process plugin scanning with the legacy semantics.
//!
//! Each candidate file is scanned by a separate worker process (`hyperion-plugin-scanner`), so
//! a plugin that crashes or hangs while loading cannot take the application down:
//!
//! * [`run_worker`] is the worker side: it loads the file, writes the legacy `PLUGIN` entries
//!   under a `HYPERION_PLUGIN_SCAN` root to the output file and exits with `0`, `42` (missing
//!   arguments) or `43` (no loadable plugin type).
//! * [`IsolatedScanner`] is the application side: it filters candidates, starts the worker,
//!   polls it every 25 ms with a 45 s watchdog (600 s for likely multi-plugin containers), and
//!   decides whether a failure quarantines (blacklists) the file or stays retryable.
//! * [`search_folders`] lists the folders to scan (format defaults, the classic Windows VST3
//!   folders, `custom_folders.txt`) and [`find_candidates`] the files in them; [`ScanReport`]
//!   keeps the per-candidate results and writes the redacted `plugin_scan_report.log`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::legacy::{self, CatalogueEntry, XmlStyle, XmlTag};
use crate::{ClapFormat, PluginFormatKind, Vst3Format};

pub(crate) mod bound;
mod cache;
mod folders;
mod reaper;
mod report;
mod schedule;
mod session;

pub use cache::{FileStamp, KnownFailure, ScanCache, cache_file_beside};

pub use bound::unbound_workers;
pub use folders::{
    SearchFolder, classic_vst3_folders, find_candidates, find_candidates_while, search_folders,
    search_folders_with,
};
pub use reaper::{CANCEL_WAIT, MAX_LINGERING, RunningWorker, TEARDOWN_LIMIT, TeardownReaper};
pub use report::{
    DUPLICATE_DETAIL, EXPORT_FILE_NAME, MAX_DETAIL_CHARS, ScanRecord, ScanReport, display_name,
    iso8601_utc, sanitise_detail,
};
pub use session::{
    ActivityCallback, FileCallback, InFlight, KNOWN_SLOW_DETAIL, LastResult, MAX_JOBS,
    ProgressCallback, STILL_SCANNING_AFTER, ScanActivity, ScanCallbacks, ScanJob, ScanPhase,
    ScanPlan, ScanProgress, ScanSummary, ScannedFile, default_formats, default_jobs,
};
/// File name of the scan report inside the plug-in database folder.
pub const REPORT_FILE_NAME: &str = report::FILE_NAME;

/// Command-line flag selecting worker mode.
pub const WORKER_FLAG: &str = "--plugin-scan-worker";
/// Root tag of the worker output.
pub const RESULT_ROOT: &str = "HYPERION_PLUGIN_SCAN";
/// Worker exit code: `--plugin` or `--output` missing.
pub const EXIT_MISSING_ARGUMENTS: i32 = 42;
/// Worker exit code: no loadable plugin type (or the output could not be written).
pub const EXIT_NO_PLUGIN_TYPES: i32 = 43;
/// Watchdog for ordinary plugin files.
pub const NORMAL_TIMEOUT: Duration = Duration::from_secs(45);
/// Watchdog for likely multi-plugin containers (shell bundles).
pub const CONTAINER_TIMEOUT: Duration = Duration::from_secs(600);
/// Worker polling interval.
pub const POLL_INTERVAL: Duration = Duration::from_millis(25);
/// How often a file's scan reports that it is still waiting, starting or running (see
/// [`IsolatedScanner::scan_file_watched`]), so that no step of a scan is silent for long.
pub const HEARTBEAT: Duration = Duration::from_millis(500);

/// What one file's isolated scan is doing, reported by [`IsolatedScanner::scan_file_watched`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkerStep {
    /// Too many answered workers are still tearing their plug-in down: waiting for one of them
    /// to end before a new one may start.
    WaitingForWorker,
    /// The worker process is being started (the system can take a while).
    StartingWorker,
    /// The worker runs and loads the plug-in.
    Running,
}

impl WorkerStep {
    /// A short English text for a status line.
    pub fn label(self) -> &'static str {
        match self {
            Self::WaitingForWorker => "waiting for a free scan worker",
            Self::StartingWorker => "starting the scan worker",
            Self::Running => "scanning",
        }
    }
}
/// Watchdog of the second pass over files that timed out (see [`IsolatedScanner::for_slow_retry`]).
/// Installed plug-ins that work have been measured at 144 s alone on a busy machine and timed
/// out under 180 s at the end of a full scan.
pub const SLOW_RETRY_TIMEOUT: Duration = Duration::from_secs(300);

/// Outcome category of one candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScanStatus {
    /// Scanned (intermediate state).
    Scanned,
    /// Plugin types were returned.
    Valid,
    /// The worker returned malformed or empty metadata.
    Failed,
    /// The worker exited abnormally.
    Crashed,
    /// The watchdog expired.
    TimedOut,
    /// Already listed; skipped.
    Duplicate,
    /// The worker found no loadable plugin type (exit code 43).
    MissingDependency,
    /// The user cancelled.
    Cancelled,
    /// Not a hostable file of the format; skipped.
    SkippedInvalid,
    /// The host's own scan worker could not be started (missing, blocked, not executable). Says
    /// nothing about the plug-in: never quarantined, and the same will happen to every other
    /// file, so a scan should stop and say so instead of going on.
    WorkerUnavailable,
}

impl ScanStatus {
    /// The user-facing label of the legacy scanner.
    pub fn label(self) -> &'static str {
        match self {
            Self::Scanned => "SCANNED",
            Self::Valid => "VALID",
            Self::Failed => "FAILED",
            Self::Crashed => "CRASHED/QUARANTINED",
            Self::TimedOut => "TIMED OUT/RETRYABLE",
            Self::Duplicate => "DUPLICATE",
            Self::MissingDependency => "NOT LOADABLE/RETRYABLE",
            Self::Cancelled => "CANCELLED",
            Self::SkippedInvalid => "REJECTED",
            Self::WorkerUnavailable => "SCANNER UNAVAILABLE/RETRYABLE",
        }
    }
}

/// Result of scanning one candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanOutcome {
    /// Outcome category.
    pub status: ScanStatus,
    /// Plugin types found (only for [`ScanStatus::Valid`]).
    pub types: Vec<CatalogueEntry>,
    /// `true` when the file must be blacklisted (quarantined) in the catalogue.
    pub blacklist: bool,
    /// Human-readable detail for the scan report.
    pub detail: String,
    /// Time spent on the candidate.
    pub duration: Duration,
    /// Worker exit code, when it exited normally.
    pub exit_code: Option<i32>,
}

impl ScanOutcome {
    /// `true` for a module that crashed the scan worker and was listed from a sandboxed rescan
    /// ([`SANDBOX_RESCAN_FLAG`]): its types are valid but it must only be loaded in a sandbox.
    /// Mark it in the catalogue with
    /// [`PluginCatalogue::set_sandbox_only`](crate::legacy::known_plugins::PluginCatalogue::set_sandbox_only)
    /// and feed [`crate::hosting::HostingPolicy::note_scan`] (it flags the module).
    pub fn is_sandbox_only(&self) -> bool {
        self.status == ScanStatus::Valid && self.detail.starts_with(SANDBOX_ONLY_PREFIX)
    }

    fn new(
        status: ScanStatus,
        blacklist: bool,
        detail: impl Into<String>,
        started: Instant,
    ) -> Self {
        Self {
            status,
            types: Vec::new(),
            blacklist,
            detail: detail.into(),
            duration: started.elapsed(),
            exit_code: None,
        }
    }
}

/// Path fragments (lower case, `\` separators) that are never scanned as VST3: other hosts'
/// private folders and other formats' folders.
const BLOCKED_VST3_FRAGMENTS: [&str; 8] = [
    r"\avid\audio\plug-ins\",
    r"\common files\avid\",
    r"\digidesign\",
    r"\pro tools\",
    r"\audio units\",
    r"\components\",
    r"\clap\",
    r"\lv2\",
];

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(extension))
}

/// Legacy candidate filter: an existing `.vst3` file or bundle outside the blocked folders, an
/// existing `.clap` file (a bundle directory on macOS), or on Linux an LV2 plugin URI (LV2
/// candidates are identifiers, not files). Other formats are not scanned.
pub fn is_hostable_path(path: &Path, format: PluginFormatKind) -> bool {
    match format {
        PluginFormatKind::Vst3 => {
            if !has_extension(path, "vst3") || !path.exists() {
                return false;
            }
            let normal = path.to_string_lossy().replace('/', "\\").to_lowercase();
            !BLOCKED_VST3_FRAGMENTS.iter().any(|f| normal.contains(f))
        }
        PluginFormatKind::Clap => {
            has_extension(path, "clap")
                && if cfg!(target_os = "macos") {
                    path.is_dir()
                } else {
                    path.is_file()
                }
        }
        PluginFormatKind::Lv2 => {
            cfg!(target_os = "linux") && path.to_str().is_some_and(crate::lv2::is_lv2_identifier)
        }
        _ => false,
    }
}

/// `true` when `moduleinfo.json` of a VST3 bundle declares more than one audio module class
/// (distinct trimmed names, case-insensitive; unnamed classes count individually).
fn module_info_declares_multiple_audio_modules(bundle: &Path) -> bool {
    let info = bundle
        .join("Contents")
        .join("Resources")
        .join("moduleinfo.json");
    let Ok(text) = std::fs::read_to_string(info) else {
        return false;
    };
    let Ok(root) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    let Some(classes) = root.get("Classes").and_then(serde_json::Value::as_array) else {
        return false;
    };
    let mut names: Vec<String> = Vec::new();
    let mut unnamed = 0usize;
    for class in classes.iter().filter_map(serde_json::Value::as_object) {
        let category = class
            .get("Category")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if !category.eq_ignore_ascii_case("Audio Module Class") {
            continue;
        }
        let name = class
            .get("Name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        if name.is_empty() {
            unnamed += 1;
        } else if !names.contains(&name) {
            names.push(name);
        }
    }
    names.len() + unnamed > 1
}

/// Legacy heuristic for VST3 shell bundles that enumerate many plugins: `moduleinfo.json`
/// lists several audio classes, or the file name contains a container word.
pub fn is_likely_multi_plugin_container(path: &Path) -> bool {
    if !has_extension(path, "vst3") {
        return false;
    }
    if path.is_dir() && module_info_declares_multiple_audio_modules(path) {
        return true;
    }
    let name = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    [
        "shell",
        "container",
        "bundle",
        "suite",
        "collection",
        "all-in-one",
        "all in one",
        "multi-plugin",
        "multipack",
    ]
    .iter()
    .any(|token| name.contains(token))
}

/// Value of `--name=value` or `--name value` in `args`.
fn option_value(args: &[OsString], name: &str) -> Option<OsString> {
    let prefix = format!("{name}=");
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let Some(text) = arg.to_str() else {
            continue;
        };
        if let Some(value) = text.strip_prefix(&prefix) {
            return Some(OsString::from(value));
        }
        if text == name {
            return iter.next().cloned();
        }
    }
    None
}

/// Where a scan worker spent its time on one file. The worker always writes `loadMs` to its
/// output root (see [`last_module_load`]); with [`TIMING_ENV`] set, also the other parts as
/// millisecond attributes (`factoryMs`, `instantiateMs`, `busesMs`, `releaseMs`, `totalMs`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanTiming {
    /// Loading the module and calling its entry point.
    pub load: Duration,
    /// Listing the factory's classes.
    pub factory: Duration,
    /// Creating and initialising the class instances.
    pub instantiate: Duration,
    /// Reading the buses of the instances.
    pub buses: Duration,
    /// Destroying the instances.
    pub release: Duration,
    /// The whole type search, module unload included.
    pub total: Duration,
}

/// Worker flag: read VST3 metadata from the module's factory without instantiating a class
/// (see [`Vst3Format::catalogue_entries_timed`]). Other formats ignore it.
pub const PROBE_FLAG: &str = "--probe";

/// Worker flag: the second look at a module that crashed its first scan worker. The worker
/// reads metadata only (as with [`PROBE_FLAG`]: no class is instantiated, where most scan
/// crashes happen) and runs the module's code under the crash shield ([`crate::shield::call`]),
/// as the sandbox host does. A module that answers is listed "sandbox only"
/// ([`ScanOutcome::is_sandbox_only`]).
pub const SANDBOX_RESCAN_FLAG: &str = "--sandbox-rescan";

/// Start of the detail of a "sandbox only" result (see [`ScanOutcome::is_sandbox_only`]).
pub const SANDBOX_ONLY_PREFIX: &str = "Sandbox only: ";

/// Worker flag: write the output file before the plug-in is torn down (destroying the
/// instances, unloading the module, the module's exit routines), then tear down and end as
/// usual. [`IsolatedScanner`] always passes it: it takes the answer as soon as it is on disk
/// and leaves the worker to its [`TeardownReaper`], which ends it only after
/// [`TEARDOWN_LIMIT`]. On the installed plug-ins measured, teardown took 20-90 s on two that
/// close databases and write a usage file there (which is why it is not skipped) and never
/// returned on two others. A worker started with the flag also ends itself a little after
/// [`TEARDOWN_LIMIT`], so that one nobody watches any more (the application has gone) does
/// not stay. A worker that does not know the flag ignores it.
pub const FAST_EXIT_FLAG: &str = "--exit-when-written";

/// How long after [`TEARDOWN_LIMIT`] a worker that is still tearing down ends itself.
const SELF_END_MARGIN: Duration = Duration::from_secs(15);

/// Ends this process now with `code`, skipping every destructor and module exit routine.
pub(crate) fn end_process_now(code: i32) -> ! {
    #[cfg(target_os = "windows")]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut core::ffi::c_void;
            fn TerminateProcess(process: *mut core::ffi::c_void, code: u32) -> i32;
        }
        // SAFETY: ends the calling process; the pseudo handle needs no closing.
        unsafe {
            // The bit pattern: a fault code (0xC0000005) is negative as an `i32`.
            TerminateProcess(GetCurrentProcess(), u32::from_ne_bytes(code.to_ne_bytes()));
        }
    }
    std::process::exit(code)
}

/// Set in an ordinary (not [`SANDBOX_RESCAN_FLAG`]) worker process: there a fault in plug-in
/// code must end the worker, as it did before the module calls were shielded, so the scanner
/// sees a crash and quarantines the file (or rescans it sandboxed) instead of a retryable
/// "not loadable".
static FAULTS_END_WORKER: AtomicBool = AtomicBool::new(false);

/// Called with a fault the crash shield contained in module code: in an ordinary scan worker it
/// ends the process with the fault's code, as the uncontained fault would have. Does nothing
/// anywhere else.
pub(crate) fn end_worker_on_fault(fault: &crate::shield::Fault) {
    if FAULTS_END_WORKER.load(Ordering::Relaxed) {
        end_process_now(i32::from_ne_bytes(fault.code.to_ne_bytes()));
    }
}

/// Set in a worker process that tears down after writing its answer (see [`FAST_EXIT_FLAG`]).
static FAST_EXIT: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// The module load time the last [`IsolatedScanner::scan_file_watched`] on this thread
    /// read from its worker's answer, with the file it was for.
    static LAST_MODULE_LOAD: std::cell::RefCell<Option<(PathBuf, Duration)>> =
        const { std::cell::RefCell::new(None) };
}

/// The module load time (library load and entry point) the scan worker measured for
/// `candidate` in the last [`IsolatedScanner::scan_file_watched`] on this thread, when that
/// scan was of `candidate` and the worker answered.
pub fn last_module_load(candidate: &Path) -> Option<Duration> {
    LAST_MODULE_LOAD.with(|last| {
        last.borrow()
            .as_ref()
            .filter(|(path, _)| path == candidate)
            .map(|(_, load)| *load)
    })
}

thread_local! {
    /// What the scan left alive for the teardown after the answer is written, in drop order.
    static DEFERRED: std::cell::RefCell<Vec<Box<dyn std::any::Any>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// `true` in a worker that tears down after writing its answer: instances and the module are
/// then handed to [`defer_teardown`] instead of being destroyed during the scan.
pub(crate) fn leaves_without_teardown() -> bool {
    FAST_EXIT.load(Ordering::Relaxed)
}

/// Keeps `item` alive until the worker's answer is written (see [`FAST_EXIT_FLAG`]). Items are
/// destroyed in the order they were handed over.
pub(crate) fn defer_teardown(item: Box<dyn std::any::Any>) {
    DEFERRED.with(|list| list.borrow_mut().push(item));
}

/// Environment variable that makes the worker write its [`ScanTiming`] to the output root, and
/// the step it is in to `<output>.phase` (so that a worker that hangs can be asked where).
pub const TIMING_ENV: &str = "HYPERION_SCAN_TIMING";

/// The phase file of this worker process, when [`TIMING_ENV`] asked for one.
static PHASE_FILE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Notes the step the scan worker is entering (see [`TIMING_ENV`]); nothing otherwise.
pub(crate) fn scan_phase(step: &str) {
    if let Some(file) = PHASE_FILE.get() {
        let _ = std::fs::write(file, step);
    }
}

/// Plugin types in the file at `plugin` for the legacy format name `format`, or why none could
/// be read.
fn find_types(
    plugin: &Path,
    format: &str,
    probe: bool,
    timing: &mut ScanTiming,
) -> Result<Vec<CatalogueEntry>, String> {
    let types = match legacy::format_kind(format) {
        Some(PluginFormatKind::Vst3) => {
            let format = Vst3Format::new();
            let types = format.catalogue_entries_timed(plugin, probe, timing);
            if leaves_without_teardown() {
                // Keeps the module loaded: unloading comes after the answer is written.
                defer_teardown(Box::new(format));
            }
            types
        }
        Some(PluginFormatKind::Clap) => ClapFormat::new().catalogue_entries(plugin),
        // LV2 candidates are plugin URIs (Linux with the `lilv` backend; elsewhere unsupported).
        Some(PluginFormatKind::Lv2) => {
            crate::lv2::Lv2Format::new().catalogue_entries(&plugin.to_string_lossy())
        }
        _ => return Err(format!("unsupported format {format}")),
    };
    types.map_err(|e| e.to_string())
}

/// Attribute of the worker output root carrying why no plugin type was found (a Hyperion
/// addition; legacy readers ignore unknown attributes).
pub const ERROR_ATTRIBUTE: &str = "error";

/// Keeps the worker from showing system dialogs (missing DLL, crash reporting) that would
/// stall it until the watchdog fires: a failing plugin must end the process at once.
#[cfg(target_os = "windows")]
pub(crate) fn suppress_error_dialogs() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetErrorMode(mode: u32) -> u32;
    }
    const SEM_FAILCRITICALERRORS: u32 = 0x0001;
    const SEM_NOGPFAULTERRORBOX: u32 = 0x0002;
    const SEM_NOOPENFILEERRORBOX: u32 = 0x8000;
    // SAFETY: sets a process-wide flag; no pointers involved.
    unsafe {
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
    }
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn suppress_error_dialogs() {}

/// Initialises OLE (and with it COM, single-threaded) on a worker's main thread, as every
/// audio application does before it loads a plug-in: plug-ins use COM in their set-up without
/// initialising it themselves (an editor may crash in `createView` without it). Never
/// uninitialised: the process ends with the worker.
#[cfg(target_os = "windows")]
pub fn init_com() {
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn OleInitialize(reserved: *mut core::ffi::c_void) -> i32;
    }
    // SAFETY: first COM call of this thread; the reserved argument must be null. A failure
    // (already initialised otherwise) leaves the thread as it was.
    unsafe {
        OleInitialize(core::ptr::null_mut());
    }
}

/// No COM off Windows.
#[cfg(not(target_os = "windows"))]
pub fn init_com() {}

/// Worker entry point (the arguments after the program name, including [`WORKER_FLAG`]).
/// Returns the process exit code.
pub fn run_worker<I, S>(args: I) -> i32
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let plugin = option_value(&args, "--plugin").filter(|v| !v.is_empty());
    let output = option_value(&args, "--output").filter(|v| !v.is_empty());
    let format = option_value(&args, "--format")
        .map_or_else(|| "VST3".to_owned(), |v| v.to_string_lossy().into_owned());
    let (Some(plugin), Some(output)) = (plugin, output) else {
        return EXIT_MISSING_ARGUMENTS;
    };
    suppress_error_dialogs();
    init_com();
    let mut root = XmlTag::new(RESULT_ROOT);
    let mut timing = ScanTiming::default();
    let timed = std::env::var_os(TIMING_ENV).is_some();
    if timed {
        let mut file = output.clone();
        file.push(".phase");
        let _ = PHASE_FILE.set(PathBuf::from(file));
    }
    // Linux and macOS: no worker outlives the application (Windows: the host's job object).
    bound::watch_parent(EXIT_NO_PLUGIN_TYPES);
    let clock = Instant::now();
    let shielded = args.iter().any(|a| a == SANDBOX_RESCAN_FLAG);
    FAULTS_END_WORKER.store(!shielded, Ordering::Relaxed);
    let probe = shielded || args.iter().any(|a| a == PROBE_FLAG);
    let fast_exit = args.iter().any(|a| a == FAST_EXIT_FLAG);
    FAST_EXIT.store(fast_exit, Ordering::Relaxed);
    let found = if shielded {
        crate::shield::install();
        crate::shield::call(|| find_types(Path::new(&plugin), &format, probe, &mut timing))
            .unwrap_or_else(|fault| {
                Err(format!(
                    "the module crashed again under the shield ({}, 0x{:08X})",
                    fault.name(),
                    fault.code
                ))
            })
    } else {
        find_types(Path::new(&plugin), &format, probe, &mut timing)
    };
    timing.total = clock.elapsed();
    scan_phase("done");
    // The module load is always reported: the host keeps it per file to send slow loaders to
    // the sandbox (see `crate::hosting::SLOW_LOAD_SANDBOX`).
    root.put_attr("loadMs", timing.load.as_millis().to_string());
    if timed {
        for (name, part) in [
            ("factoryMs", timing.factory),
            ("instantiateMs", timing.instantiate),
            ("busesMs", timing.buses),
            ("releaseMs", timing.release),
            ("totalMs", timing.total),
        ] {
            root.put_attr(name, part.as_millis().to_string());
        }
    }
    match found {
        Ok(types) => {
            for description in types {
                if !description.name.is_empty() && description.format == format {
                    root.push_tag(description.to_xml());
                }
            }
            if root.tags().next().is_none() {
                root.put_attr(ERROR_ATTRIBUTE, "the module lists no audio plug-in type");
            }
        }
        Err(error) => {
            root.put_attr(ERROR_ATTRIBUTE, error);
        }
    }
    let output = PathBuf::from(output);
    let text = root.render(&XmlStyle::default());
    let written = output.parent().is_none_or(Path::exists)
        && if fast_exit {
            // The scanner reads the file while this process is still alive: it must appear
            // whole.
            let mut part = output.clone().into_os_string();
            part.push(".part");
            std::fs::write(&part, text).is_ok() && std::fs::rename(&part, &output).is_ok()
        } else {
            std::fs::write(&output, text).is_ok()
        };
    let code = if written && root.tags().next().is_some() {
        0
    } else {
        EXIT_NO_PLUGIN_TYPES
    };
    if fast_exit {
        // The answer is on disk. The scanner's reaper limits how long this takes; the thread
        // is for the case that the scanner is no longer there. Detached by design:
        // it ends this worker process, so joining it would wait for the exit it forces.
        let _ = std::thread::Builder::new()
            .name("scan worker self end".to_owned())
            .spawn(move || {
                std::thread::sleep(TEARDOWN_LIMIT + SELF_END_MARGIN);
                end_process_now(code);
            });
        scan_phase("teardown");
        let deferred = DEFERRED.with(|list| std::mem::take(&mut *list.borrow_mut()));
        for item in deferred {
            drop(item);
        }
        scan_phase("process exit");
    }
    code
}

/// The reason of a worker that ended without an answer, with its exit code (on Windows the
/// exception code of a crash, such as `0xC0000005`), so that a quarantine says how it ended.
fn crash_detail(code: Option<i32>) -> String {
    match code {
        Some(code) => format!(
            "Isolated worker exited abnormally (exit 0x{:08X})",
            u32::from_ne_bytes(code.to_ne_bytes())
        ),
        None => "Isolated worker exited abnormally (ended by a signal or killed)".to_owned(),
    }
}

/// How long a killed worker process is waited for before it is given up on.
pub(crate) const REAP_LIMIT: Duration = Duration::from_secs(5);

/// Kills a worker process and collects it, waiting at most [`REAP_LIMIT`]: a process that
/// cannot be ended (the kill was refused) must not hold the scan forever. `false` when it was
/// still there at the limit.
pub(crate) fn kill_and_reap(child: &mut std::process::Child) -> bool {
    let _ = child.kill();
    let until = Instant::now() + REAP_LIMIT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return true,
            Ok(None) => {}
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The failure reason a worker left in its output file, if any.
fn worker_error(output: &Path) -> Option<String> {
    let text = std::fs::read(output).ok()?;
    let xml = XmlTag::parse(&String::from_utf8_lossy(&text)).ok()?;
    xml.attribute(ERROR_ATTRIBUTE)
        .filter(|e| !e.is_empty())
        .map(str::to_owned)
}

/// Time source of the scan watchdogs. The default is the system's monotonic clock; a test passes
/// its own so that a watchdog does not depend on how busy the machine is.
pub trait ScanClock: Send + Sync + std::fmt::Debug {
    /// Time since a fixed origin. Never goes back. Called on the scanning thread: once when a
    /// file's scan starts and once per poll of its worker.
    fn now(&self) -> Duration;
}

/// The system's monotonic clock.
#[derive(Debug)]
struct SystemClock(Instant);

impl ScanClock for SystemClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
}

/// Longest the system may take to start a worker process. Starting one is normally a matter of
/// milliseconds, but the call can block for as long as the system likes (and Rust's standard
/// library starts one process at a time, so one blocked start holds up every other one).
pub(crate) const SPAWN_LIMIT: Duration = Duration::from_secs(60);

/// Runs `start` (a process start) on its own thread and gives up after `limit` with a
/// [`std::io::ErrorKind::TimedOut`] error, so a start that the system never finishes is a
/// reported failure instead of a scan that never ends.
///
/// The thread is joined when the start ends in time. A start that is still blocked in the
/// system cannot be cancelled: its thread stays behind until the call returns, and a process
/// that does start late is killed there.
#[cfg(test)]
pub(crate) fn start_within(
    limit: Duration,
    start: impl FnOnce() -> std::io::Result<Child> + Send + 'static,
) -> std::io::Result<Child> {
    start_within_ticking(limit, start, &|_| {})
}

/// Start threads given up on at [`SPAWN_LIMIT`] (still blocked in the system): kept and joined
/// by a later start once they have returned (real-time rules, non-RT threads).
static LATE_STARTS: hyperion_rt::thread::LateJoins = hyperion_rt::thread::LateJoins::new();

/// [`start_within`] that calls `tick` with the time waited about every [`HEARTBEAT`] while the
/// start has not returned.
pub(crate) fn start_within_ticking(
    limit: Duration,
    start: impl FnOnce() -> std::io::Result<Child> + Send + 'static,
    tick: &dyn Fn(Duration),
) -> std::io::Result<Child> {
    let begun = Instant::now();
    LATE_STARTS.join_ended();
    let (done, started) = std::sync::mpsc::sync_channel(1);
    let thread = std::thread::Builder::new()
        .name("hyperion scan worker start".to_owned())
        .spawn(move || {
            // Nobody waits any more: the process is not wanted.
            if let Err(std::sync::mpsc::SendError(Ok(mut late))) = done.send(start()) {
                kill_and_reap(&mut late);
            }
        })?;
    loop {
        let Some(left) = limit
            .checked_sub(begun.elapsed())
            .filter(|left| !left.is_zero())
        else {
            // Still in the system call: joined by a later start once it has returned.
            LATE_STARTS.keep(thread);
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("the process did not start within {} s", limit.as_secs()),
            ));
        };
        match started.recv_timeout(left.min(HEARTBEAT)) {
            Ok(result) => {
                let _ = thread.join();
                return result;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => tick(begun.elapsed()),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                // The thread ended without an answer (it panicked): it has returned.
                let _ = thread.join();
                return Err(std::io::Error::other("the process start thread ended"));
            }
        }
    }
}

/// Why `worker` cannot be a program, when its first bytes already say so (Windows: no `MZ`
/// header). A file that cannot be read is left to the process start, which reports the system's
/// own error.
#[cfg(windows)]
pub(crate) fn not_a_program(worker: &Path) -> Option<&'static str> {
    use std::io::Read as _;

    let mut magic = [0u8; 2];
    let mut file = std::fs::File::open(worker).ok()?;
    match file.read_exact(&mut magic) {
        Ok(()) if magic == *b"MZ" => None,
        Ok(()) => Some("the file is not a Windows executable"),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            Some("the file is not a Windows executable")
        }
        Err(_) => None,
    }
}

/// Other systems report a file that is no program from the start itself.
#[cfg(not(windows))]
pub(crate) fn not_a_program(_worker: &Path) -> Option<&'static str> {
    None
}

/// Application side of isolated scanning.
#[derive(Debug, Clone)]
pub struct IsolatedScanner {
    worker: PathBuf,
    timeout: Duration,
    container_timeout: Duration,
    temp_dir: PathBuf,
    env: Vec<(OsString, OsString)>,
    clock: Arc<dyn ScanClock>,
    probe: bool,
    sandbox_rescan: bool,
    reaper: TeardownReaper,
}

impl IsolatedScanner {
    /// Scanner that runs `worker` (the `hyperion-plugin-scanner` executable).
    pub fn new(worker: impl Into<PathBuf>) -> Self {
        Self {
            worker: worker.into(),
            timeout: NORMAL_TIMEOUT,
            container_timeout: CONTAINER_TIMEOUT,
            temp_dir: std::env::temp_dir(),
            env: Vec::new(),
            clock: Arc::new(SystemClock(Instant::now())),
            probe: false,
            sandbox_rescan: false,
            reaper: TeardownReaper::new(),
        }
    }

    /// Hands answered workers to `reaper` instead of the scanner's own (tests; or to share
    /// one between scanners).
    #[must_use]
    pub fn with_reaper(mut self, reaper: TeardownReaper) -> Self {
        self.reaper = reaper;
        self
    }

    /// The workers that have answered and are still tearing down. A scan that ends normally
    /// leaves them to finish; keep a clone to end them earlier
    /// ([`TeardownReaper::end_all`]), for example when the application exits.
    pub fn reaper(&self) -> &TeardownReaper {
        &self.reaper
    }

    /// Asks the worker for metadata only ([`PROBE_FLAG`]) when `probe`.
    #[must_use]
    pub fn with_probe(mut self, probe: bool) -> Self {
        self.probe = probe;
        self
    }

    /// The scanner for the second look at a module that crashed its worker
    /// ([`SANDBOX_RESCAN_FLAG`]): same worker, watchdogs and settings.
    #[must_use]
    pub fn for_sandbox_rescan(&self) -> Self {
        let mut rescan = self.clone();
        rescan.sandbox_rescan = true;
        rescan
    }

    /// Measures the watchdogs with `clock` instead of the system's clock (tests).
    pub fn with_clock(mut self, clock: Arc<dyn ScanClock>) -> Self {
        self.clock = clock;
        self
    }

    /// Overrides the watchdogs (ordinary files, likely containers).
    #[must_use]
    pub fn with_timeouts(mut self, normal: Duration, container: Duration) -> Self {
        self.timeout = normal;
        self.container_timeout = container;
        self
    }

    /// The scanner for a second pass over the files that timed out: same worker and settings,
    /// ordinary files get [`SLOW_RETRY_TIMEOUT`] (containers keep their watchdog). Run the
    /// second pass one file at a time after the first pass: on a real installation most legacy
    /// timeouts are cold loads that finish in 45-120 s when the scan does not compete with
    /// other work. A file that times out again stays retryable and is never blacklisted (legacy
    /// rule).
    #[must_use]
    pub fn for_slow_retry(&self) -> Self {
        let mut retry = self.clone();
        retry.timeout = retry.timeout.max(SLOW_RETRY_TIMEOUT);
        retry
    }

    /// Directory for the worker output files (default: the system temporary directory).
    #[must_use]
    pub fn with_temp_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.temp_dir = dir.into();
        self
    }

    /// Adds an environment variable for the worker process.
    #[must_use]
    pub fn with_env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    fn output_path(&self) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        self.temp_dir.join(format!(
            "hyperion-plugin-scan-{:x}-{stamp:x}-{:x}.xml",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    /// Scans one candidate. `cancel` is polled while the worker runs; a cancelled or timed-out
    /// worker is killed and the file stays retryable.
    pub fn scan_file(
        &self,
        candidate: &Path,
        format: PluginFormatKind,
        cancel: &AtomicBool,
    ) -> ScanOutcome {
        self.scan_file_watched(candidate, format, cancel, &|_, _| {})
    }

    /// [`IsolatedScanner::scan_file`] that tells `on_step` what it is doing: when it starts
    /// waiting for a free worker, starts the worker and the worker runs, and again about every
    /// [`HEARTBEAT`] while one of these lasts. The duration is the time spent in that step (for
    /// [`WorkerStep::Running`], on the watchdog's clock). Called on the calling thread; keep it
    /// short.
    pub fn scan_file_watched(
        &self,
        candidate: &Path,
        format: PluginFormatKind,
        cancel: &AtomicBool,
        on_step: &dyn Fn(WorkerStep, Duration),
    ) -> ScanOutcome {
        let started = Instant::now();
        LAST_MODULE_LOAD.with(|last| last.borrow_mut().take());
        let format_name = legacy::format_name(format);
        if !is_hostable_path(candidate, format) {
            return ScanOutcome::new(
                ScanStatus::SkippedInvalid,
                false,
                format!("Not a hostable {format_name} plug-in"),
                started,
            );
        }
        // Too many workers still tearing down: one of them has to end first. The watchdog
        // counts from here.
        if !self.reaper.has_room() {
            let waiting = Instant::now();
            on_step(WorkerStep::WaitingForWorker, Duration::ZERO);
            let last = std::cell::Cell::new(waiting);
            self.reaper.wait_for_room_ticking(cancel, &|| {
                if last.get().elapsed() >= HEARTBEAT {
                    last.set(Instant::now());
                    on_step(WorkerStep::WaitingForWorker, waiting.elapsed());
                }
            });
        }
        // The scan was cancelled, or the application is ending its workers.
        let stopping = || cancel.load(Ordering::Acquire) || self.reaper.is_closing();
        if stopping() {
            return ScanOutcome::new(ScanStatus::Cancelled, false, "Cancelled safely", started);
        }
        let watched_from = self.clock.now();
        let output = self.output_path();
        let _ = std::fs::remove_file(&output);
        let mut plugin_arg = OsString::from("--plugin=");
        plugin_arg.push(candidate.as_os_str());
        let mut output_arg = OsString::from("--output=");
        output_arg.push(output.as_os_str());
        // A worker file that is no program is never handed to the system: the start of such a
        // file has been seen to block without end, and with it every other
        // process start of the application.
        if let Some(reason) = not_a_program(&self.worker) {
            return ScanOutcome::new(
                ScanStatus::WorkerUnavailable,
                false,
                format!(
                    "Could not start isolated scan worker {}: {reason}",
                    self.worker.display()
                ),
                started,
            );
        }
        let mut command = Command::new(&self.worker);
        command
            .arg(WORKER_FLAG)
            .arg(plugin_arg)
            .arg(format!("--format={format_name}"))
            .arg(output_arg)
            .args(self.probe.then_some(PROBE_FLAG))
            .args(self.sandbox_rescan.then_some(SANDBOX_RESCAN_FLAG))
            .arg(FAST_EXIT_FLAG)
            .envs(self.env.iter().map(|(k, v)| (k, v)))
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
        on_step(WorkerStep::StartingWorker, Duration::ZERO);
        let child = start_within_ticking(SPAWN_LIMIT, move || command.spawn(), &|waited| {
            on_step(WorkerStep::StartingWorker, waited);
        });
        let child = match child {
            Ok(child) => {
                // It ends with this process, however that ends.
                bound::bind_to_host(&child);
                self.reaper.track(child)
            }
            // The host's own worker is missing or blocked: that says nothing about the plug-in,
            // so it stays retryable and is never quarantined. (The legacy host recorded a plain
            // failure here, which blacklisted every plug-in of an installation whose scanner
            // executable was missing.)
            Err(error) => {
                return ScanOutcome::new(
                    ScanStatus::WorkerUnavailable,
                    false,
                    format!(
                        "Could not start isolated scan worker {}: {error}",
                        self.worker.display()
                    ),
                    started,
                );
            }
        };

        let container = is_likely_multi_plugin_container(candidate);
        let timeout = if container {
            self.container_timeout
        } else {
            self.timeout
        };
        // Set when the worker's answer appeared while it was still running.
        let mut answered = false;
        on_step(WorkerStep::Running, Duration::ZERO);
        let mut last_beat = Duration::ZERO;
        let status = loop {
            let Some(polled) = child.with(Child::try_wait) else {
                // Ended by the reaper (the application is exiting).
                let _ = std::fs::remove_file(&output);
                return ScanOutcome::new(ScanStatus::Cancelled, false, "Cancelled safely", started);
            };
            match polled {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {}
                Err(_) => break None,
            }
            if output.is_file() {
                // It has answered and is tearing the plug-in down: the next file need not
                // wait for that.
                answered = true;
                break None;
            }
            if stopping() {
                child.with(kill_and_reap);
                let _ = std::fs::remove_file(&output);
                return ScanOutcome::new(ScanStatus::Cancelled, false, "Cancelled safely", started);
            }
            let running = self.clock.now().saturating_sub(watched_from);
            if running > timeout {
                child.with(kill_and_reap);
                let _ = std::fs::remove_file(&output);
                return ScanOutcome::new(
                    ScanStatus::TimedOut,
                    false,
                    format!(
                        "{} second watchdog expired; retry is allowed",
                        timeout.as_secs()
                    ),
                    started,
                );
            }
            if running.saturating_sub(last_beat) >= HEARTBEAT {
                last_beat = running;
                on_step(WorkerStep::Running, running);
            }
            std::thread::sleep(POLL_INTERVAL);
        };

        if answered && let Some(child) = child.take() {
            self.reaper.adopt(child);
        }
        let code = status.and_then(|s| s.code());
        // A worker that is still tearing down, or died there (its answer is renamed into place
        // only when whole), has answered: the answer stands in for its exit code.
        let died_after_answer = output.is_file() && !matches!(code, Some(0 | EXIT_NO_PLUGIN_TYPES));
        let exit_code = if answered || died_after_answer {
            let listed = std::fs::read(&output)
                .is_ok_and(|bytes| String::from_utf8_lossy(&bytes).contains("<PLUGIN "));
            Some(if listed { 0 } else { EXIT_NO_PLUGIN_TYPES })
        } else {
            code
        };
        if exit_code != Some(0) || !output.is_file() {
            let missing = exit_code == Some(EXIT_NO_PLUGIN_TYPES);
            let reason = if missing { worker_error(&output) } else { None };
            let _ = std::fs::remove_file(&output);
            let mut outcome = if missing {
                let detail = match reason {
                    Some(reason) => format!("No loadable plug-in type was returned: {reason}"),
                    None => "No loadable plug-in type was returned".to_owned(),
                };
                ScanOutcome::new(ScanStatus::MissingDependency, false, detail, started)
            } else {
                // Shell bundles may die while enumerating a large catalogue: keep them
                // retryable; ordinary plugins are quarantined.
                ScanOutcome::new(
                    ScanStatus::Crashed,
                    !container,
                    crash_detail(exit_code),
                    started,
                )
            };
            outcome.exit_code = exit_code;
            return outcome;
        }

        let text = std::fs::read(&output).map(|b| String::from_utf8_lossy(&b).into_owned());
        let _ = std::fs::remove_file(&output);
        let xml = text
            .ok()
            .and_then(|t| XmlTag::parse(&t).ok())
            .filter(|x| x.is_named(RESULT_ROOT));
        let Some(xml) = xml else {
            let mut outcome = ScanOutcome::new(
                ScanStatus::Failed,
                !container,
                "Worker returned malformed metadata",
                started,
            );
            outcome.exit_code = exit_code;
            return outcome;
        };
        if let Some(load) = xml
            .attribute("loadMs")
            .and_then(|ms| ms.parse::<u64>().ok())
        {
            let load = (candidate.to_path_buf(), Duration::from_millis(load));
            LAST_MODULE_LOAD.with(|last| *last.borrow_mut() = Some(load));
        }
        let types: Vec<_> = xml
            .tags()
            .filter_map(CatalogueEntry::from_xml)
            .filter(|d| {
                d.format == format_name
                    && !d.name.is_empty()
                    && is_hostable_path(Path::new(&d.location), format)
            })
            .collect();
        if types.is_empty() {
            let mut outcome = ScanOutcome::new(
                ScanStatus::Failed,
                !container,
                format!("No valid {format_name} metadata was returned"),
                started,
            );
            outcome.exit_code = exit_code;
            return outcome;
        }
        let mut outcome = ScanOutcome::new(
            ScanStatus::Valid,
            false,
            if self.sandbox_rescan {
                format!(
                    "{SANDBOX_ONLY_PREFIX}{} {format_name} type(s) returned by a sandboxed \
                     metadata scan after the module crashed its scan worker; loads sandboxed",
                    types.len()
                )
            } else {
                format!("{} {format_name} type(s) returned", types.len())
            },
            started,
        );
        outcome.types = types;
        outcome.exit_code = exit_code;
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file that is no program is recognised without starting it; a real program and a
    /// missing file are left to the process start.
    #[cfg(windows)]
    #[test]
    fn a_worker_file_that_is_no_program_is_recognised() {
        let dir = std::env::temp_dir().join(format!("hyperion-scan-magic-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let text = dir.join("text.exe");
        std::fs::write(&text, b"this is not an executable").unwrap();
        let empty = dir.join("empty.exe");
        std::fs::write(&empty, b"").unwrap();
        assert!(not_a_program(&text).is_some());
        assert!(not_a_program(&empty).is_some());
        assert_eq!(not_a_program(&std::env::current_exe().unwrap()), None);
        assert_eq!(not_a_program(&dir.join("missing.exe")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A process start that the system does not finish is a timeout error within the limit;
    /// one that fails in time hands its own error on.
    #[test]
    fn a_blocked_process_start_is_a_timeout_error() {
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let began = Instant::now();
        let error = start_within(Duration::from_millis(50), move || {
            // Stands for a start that is stuck in the system until the test lets it go.
            let _ = blocked.recv();
            Err(std::io::Error::other("released"))
        })
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            error.to_string().contains("did not start within"),
            "{error}"
        );
        assert!(
            began.elapsed() < Duration::from_secs(30),
            "gave up at the limit"
        );
        // The stuck start's thread is kept, not dropped, and joined once it has returned.
        assert!(LATE_STARTS.join_ended() >= 1, "the stuck thread is kept");
        drop(release);
        let joined = Instant::now();
        while LATE_STARTS.join_ended() > 0 {
            assert!(
                joined.elapsed() < Duration::from_secs(10),
                "the released thread is joined"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let error = start_within(Duration::from_secs(30), || {
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        })
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn option_parsing() {
        let a = args(&[WORKER_FLAG, "--plugin=C:\\x.vst3", "--output", "out.xml"]);
        assert_eq!(option_value(&a, "--plugin"), Some("C:\\x.vst3".into()));
        assert_eq!(option_value(&a, "--output"), Some("out.xml".into()));
        assert_eq!(option_value(&a, "--format"), None);
    }

    #[test]
    fn slow_retry_extends_only_the_ordinary_watchdog() {
        let first = IsolatedScanner::new("worker").with_env("K", "V");
        // The legacy watchdogs: 45 s for an ordinary plug-in, 600 s for a container.
        assert_eq!(first.timeout, NORMAL_TIMEOUT);
        assert_eq!(first.container_timeout, CONTAINER_TIMEOUT);
        assert_eq!(NORMAL_TIMEOUT, Duration::from_secs(45));
        assert_eq!(CONTAINER_TIMEOUT, Duration::from_secs(600));
        let retry = first.for_slow_retry();
        assert_eq!(retry.timeout, SLOW_RETRY_TIMEOUT);
        assert_eq!(retry.container_timeout, CONTAINER_TIMEOUT);
        assert_eq!(retry.env, first.env);
        // A longer watchdog chosen by the caller is kept.
        let long = IsolatedScanner::new("worker")
            .with_timeouts(Duration::from_secs(300), CONTAINER_TIMEOUT)
            .for_slow_retry();
        assert_eq!(long.timeout, Duration::from_secs(300));
    }

    #[test]
    fn worker_reports_why_no_type_was_found() {
        let dir = std::env::temp_dir().join(format!("hyperion-scan-why-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let output = dir.join("out.xml");
        let missing = dir.join("Missing.vst3");
        let code = run_worker(args(&[
            WORKER_FLAG,
            &format!("--plugin={}", missing.display()),
            &format!("--output={}", output.display()),
        ]));
        assert_eq!(code, EXIT_NO_PLUGIN_TYPES);
        let reason = worker_error(&output).unwrap();
        assert!(!reason.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_rejects_missing_arguments() {
        assert_eq!(run_worker(args(&[WORKER_FLAG])), EXIT_MISSING_ARGUMENTS);
        assert_eq!(
            run_worker(args(&[WORKER_FLAG, "--plugin=x.vst3"])),
            EXIT_MISSING_ARGUMENTS
        );
        assert_eq!(
            run_worker(args(&[WORKER_FLAG, "--plugin=", "--output=o.xml"])),
            EXIT_MISSING_ARGUMENTS
        );
    }

    #[test]
    fn labels() {
        assert_eq!(ScanStatus::Crashed.label(), "CRASHED/QUARANTINED");
        assert_eq!(ScanStatus::SkippedInvalid.label(), "REJECTED");
        assert_eq!(
            ScanStatus::MissingDependency.label(),
            "NOT LOADABLE/RETRYABLE"
        );
    }

    #[test]
    fn container_names_and_module_info() {
        let dir = std::env::temp_dir().join(format!("hyperion-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bundle = dir.join("Plain.vst3");
        let resources = bundle.join("Contents").join("Resources");
        std::fs::create_dir_all(&resources).unwrap();
        assert!(!is_likely_multi_plugin_container(&bundle));
        std::fs::write(
            resources.join("moduleinfo.json"),
            r#"{"Classes":[{"Category":"Audio Module Class","Name":"A"},
                {"Category":"Audio Module Class","Name":" a "},
                {"Category":"Component Controller Class","Name":"B"}]}"#,
        )
        .unwrap();
        assert!(
            !is_likely_multi_plugin_container(&bundle),
            "same name twice"
        );
        std::fs::write(
            resources.join("moduleinfo.json"),
            r#"{"Classes":[{"Category":"Audio Module Class","Name":"A"},
                {"Category":"audio module class","Name":"B"}]}"#,
        )
        .unwrap();
        assert!(is_likely_multi_plugin_container(&bundle));
        assert!(is_likely_multi_plugin_container(Path::new(
            "Waves Shell 14.vst3"
        )));
        assert!(is_likely_multi_plugin_container(Path::new(
            "x/All-in-One.vst3"
        )));
        assert!(!is_likely_multi_plugin_container(Path::new("Shell.clap")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hostable_paths() {
        let dir = std::env::temp_dir().join(format!("hyperion-hostable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let good = dir.join("Good.vst3");
        let blocked = dir.join("Pro Tools").join("Bad.vst3");
        let clap = dir.join("Good.clap");
        std::fs::create_dir_all(&good).unwrap();
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::write(&clap, b"").unwrap();
        assert!(is_hostable_path(&good, PluginFormatKind::Vst3));
        assert!(!is_hostable_path(&blocked, PluginFormatKind::Vst3));
        assert!(!is_hostable_path(
            &dir.join("Missing.vst3"),
            PluginFormatKind::Vst3
        ));
        assert!(!is_hostable_path(&good, PluginFormatKind::Lv2));
        assert_eq!(
            is_hostable_path(Path::new("urn:hyperion:test"), PluginFormatKind::Lv2),
            cfg!(target_os = "linux"),
            "LV2 candidates are plugin URIs, scanned on Linux only"
        );
        assert_eq!(
            is_hostable_path(&clap, PluginFormatKind::Clap),
            !cfg!(target_os = "macos")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
