//! A whole plug-in scan as one background job with live progress.
//!
//! The pieces (search folders, candidate walk, isolated worker with a watchdog, report) are in
//! the sibling modules; [`ScanJob`] runs them in order on its own thread so the application
//! never waits on a plug-in:
//!
//! 1. **Discovering**: the folders are walked one by one for candidates of every format.
//! 2. **Scanning**: each candidate goes through [`IsolatedScanner::scan_file`]: its own worker
//!    process, killed when its watchdog expires. A file that crashes, hangs or is not a plug-in
//!    is counted as skipped, recorded in the report and the scan moves on. Up to
//!    [`ScanPlan::jobs`] workers run at a time. The counts follow the order the files finish
//!    in; the report, the summary and the file callback keep candidate order. With
//!    [`ScanPlan::cache`], a file that has not changed since it last scanned valid is answered
//!    from the cache without starting a worker. Two files of one vendor never run at the same
//!    time, and a file whose first attempt timed out gets its second, longer attempt in a long
//!    queue that runs alongside (see the `schedule` module); its result counts once, when that
//!    attempt ends.
//! 3. **Retrying**: files that crashed their worker get a sandboxed look, and files that said
//!    "no loadable type" only after a while one more attempt, one at a time.
//! 4. **Finished** (or **Cancelled**): always reached, also with nothing found. A scan that
//!    found no plug-in says so; it never stays in "discovering".
//!
//! [`ScanJob::progress`] is a snapshot for a UI that polls; the optional callback is called on
//! the scan thread after every change. [`ScanProgress::status_line`] is a ready one-line text.
//!
//! No step is silent: besides the counts, [`ScanActivity`] ([`ScanJob::activity`], or the
//! [`ScanCallbacks::activity`] callback) says what the scan is doing right now: which files
//! are in flight and since when, the sub-step (walking a folder, waiting for or starting a
//! worker, saving the cache) and the last file that finished. While one file is slow the
//! callbacks keep coming about every [`super::HEARTBEAT`].

use std::cell::Cell;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::cache::{FileStamp, ScanCache};
use super::schedule::{self, Schedule};
use super::{
    HEARTBEAT, IsolatedScanner, SLOW_RETRY_TIMEOUT, ScanOutcome, ScanReport, ScanStatus,
    WorkerStep, display_name, folders, search_folders,
};
use crate::PluginFormatKind;

/// After this long on one file a status line says "Still scanning" with the seconds.
pub const STILL_SCANNING_AFTER: Duration = Duration::from_secs(2);

/// Folder entries looked at between two progress events of the folder walk.
const WALK_EVENT_EVERY: usize = 64;

/// Most worker processes a scan runs at a time.
pub const MAX_JOBS: usize = 4;

/// Report detail of a file that is not scanned because its last, long attempt timed out and
/// the file has not changed (see [`ScanPlan::cache`]). A scan with [`ScanPlan::refresh`] tries
/// it again.
pub const KNOWN_SLOW_DETAIL: &str =
    "Timed out in the last scan and unchanged since; not scanned (a full rescan tries it again)";

/// Start of the detail of a file that is on the plan's quarantine list.
const QUARANTINED_DETAIL: &str = "Quarantined by an earlier scan";

/// Start of the detail of a file this scan quarantines; the rest says why.
pub(crate) const QUARANTINE_REASON: &str = "Quarantined";

/// How long a lone attempt waits for other workers of this scanner to end.
const ALONE_WAIT: Duration = Duration::from_secs(120);

/// New cache entries after which the cache file is written while the scan goes on.
const CACHE_SAVE_EVERY: usize = 32;

/// How long a worker must have worked on a file before its "no loadable type" answer gets a
/// second attempt: a module that is not one, or misses a DLL, fails within milliseconds and
/// fails the same way again, while a plug-in that loads its content or checks its licence under
/// a parallel cold scan takes seconds and loads on its own.
pub const NOT_LOADABLE_RETRY_AFTER: Duration = Duration::from_secs(2);

/// `true` for a "no loadable type" result that gets a second attempt in the same scan
/// ([`NOT_LOADABLE_RETRY_AFTER`]).
fn slow_not_loadable(outcome: &ScanOutcome) -> bool {
    outcome.status == ScanStatus::MissingDependency && outcome.duration >= NOT_LOADABLE_RETRY_AFTER
}

/// Worker processes a scan runs at a time unless the plan says otherwise: half the machine's
/// logical processors, at least 1 and at most [`MAX_JOBS`].
pub fn default_jobs() -> usize {
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    (cores / 2).clamp(1, MAX_JOBS)
}

/// What a scan covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanPlan {
    /// Folders to search, in order (see [`search_folders`]).
    pub folders: Vec<PathBuf>,
    /// Formats to look for in each folder.
    pub formats: Vec<PluginFormatKind>,
    /// Candidates that are not scanned (quarantined files from the catalogue's blacklist);
    /// compared with the candidate path ignoring case. They count as skipped.
    pub quarantined: Vec<String>,
    /// Watchdog of the second attempt at files that timed out; `None` skips that pass.
    pub retry_timeout: Option<Duration>,
    /// Home folder replaced by `<user-home>` in report details (`None`: the current user's).
    pub home: Option<String>,
    /// Worker processes of the first pass at a time (clamped to 1..=[`MAX_JOBS`]; the retry
    /// pass always runs one at a time). Default [`default_jobs`].
    pub jobs: usize,
    /// The scan cache file (see [`super::ScanCache`]); `None` scans every file.
    pub cache: Option<PathBuf>,
    /// Scan every file even when the cache knows it ("rescan verified"); the cache is still
    /// updated with the results.
    pub refresh: bool,
    /// Ask the worker for metadata only ([`super::PROBE_FLAG`]): VST3 classes are not
    /// instantiated, so the channel totals of the entries are the usual ones for their
    /// sub-categories, not read from the plug-in.
    pub probe: bool,
    /// Candidates scanned besides the ones found in `folders` (a rescan of chosen files).
    pub files: Vec<(PathBuf, PluginFormatKind)>,
    /// Give a module that crashed its scan worker in this scan a second look in a sandboxed,
    /// metadata-only worker ([`super::SANDBOX_RESCAN_FLAG`]); one that answers is listed
    /// "sandbox only" ([`ScanOutcome::is_sandbox_only`]) instead of quarantined. Default on.
    pub sandbox_rescan: bool,
}

/// The formats a standard scan looks for: VST3 and CLAP, plus LV2 where this build can scan it
/// (Linux with the `lv2-lilv` feature; the legacy host scanned LV2 on Linux only).
pub fn default_formats() -> Vec<PluginFormatKind> {
    let mut formats = vec![PluginFormatKind::Vst3, PluginFormatKind::Clap];
    if cfg!(all(target_os = "linux", feature = "lv2-lilv")) {
        formats.push(PluginFormatKind::Lv2);
    }
    formats
}

impl ScanPlan {
    /// The standard scan: the default VST3 and CLAP folders of this machine (common and
    /// per-user folders, `CLAP_PATH`, the classic Windows VST3 folders; the LV2 folders where
    /// LV2 is scanned), then the user's `custom` folders; [`default_formats`]; one slow retry.
    pub fn standard(custom: &[String]) -> Self {
        Self::with_folders(search_folders(custom).into_iter().map(|f| f.path).collect())
    }

    /// The standard scan over exactly `folders`.
    pub fn with_folders(folders: Vec<PathBuf>) -> Self {
        Self {
            folders,
            formats: default_formats(),
            quarantined: Vec::new(),
            retry_timeout: Some(SLOW_RETRY_TIMEOUT),
            home: None,
            jobs: default_jobs(),
            cache: None,
            refresh: false,
            probe: false,
            files: Vec::new(),
            sandbox_rescan: true,
        }
    }

    /// This plan with the scan cache kept beside the plug-in database `database`
    /// ([`super::cache_file_beside`]). The application's scans set it: quarantine reasons, the
    /// long-retry marks and the measured module load times that send slow loaders to the
    /// sandbox ([`crate::hosting::SLOW_LOAD_SANDBOX`]) then survive a restart.
    #[must_use]
    pub fn cache_beside(mut self, database: &Path) -> Self {
        self.cache = Some(super::cache_file_beside(database));
        self
    }
}

/// Where a scan is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScanPhase {
    /// Walking the folders for candidates.
    Discovering,
    /// Scanning the candidates.
    Scanning,
    /// Second attempt at the files that timed out.
    Retrying,
    /// Done; the counts are final.
    Finished,
    /// Stopped by [`ScanJob::cancel`]; the counts cover what was scanned.
    Cancelled,
    /// The scan could not go on (the scan worker could not be started, or the scan thread
    /// ended unexpectedly); the counts cover what was scanned and [`ScanProgress::failure`]
    /// has the reason when one is known.
    Failed,
}

/// A snapshot of a running or finished scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanProgress {
    /// Current phase.
    pub phase: ScanPhase,
    /// Folders in the plan.
    pub folders: usize,
    /// Folders searched so far.
    pub folders_searched: usize,
    /// Candidate files found so far (final once scanning starts).
    pub candidates: usize,
    /// Candidates handled so far in the current pass.
    pub scanned: usize,
    /// Files given a second attempt: long attempts in the first pass (timeouts), then the
    /// files of the retry pass.
    /// By design this can include healthy files: the first-pass watchdog is one wall-clock limit
    /// for every file, so on a loaded machine a slow but working plug-in times out too and gets
    /// its second chance here, under [`ScanPlan::retry_timeout`].
    pub retries: usize,
    /// Plug-in types found in valid files.
    pub plugins_found: usize,
    /// Files that gave at least one plug-in.
    pub valid_files: usize,
    /// Files handled without giving a plug-in: crashed, timed out, not loadable, rejected,
    /// quarantined.
    pub skipped: usize,
    /// The folder or file being worked on.
    pub current: Option<PathBuf>,
    /// Why the scan stopped, for [`ScanPhase::Failed`] with a known reason.
    pub failure: Option<String>,
}

impl ScanProgress {
    fn new(folders: usize) -> Self {
        Self {
            phase: ScanPhase::Discovering,
            folders,
            folders_searched: 0,
            candidates: 0,
            scanned: 0,
            retries: 0,
            plugins_found: 0,
            valid_files: 0,
            skipped: 0,
            current: None,
            failure: None,
        }
    }

    /// `true` once the scan has ended, however it ended.
    pub fn is_done(&self) -> bool {
        matches!(
            self.phase,
            ScanPhase::Finished | ScanPhase::Cancelled | ScanPhase::Failed
        )
    }

    /// Completed share of the current phase, 0 to 1 (1 when done).
    pub fn fraction(&self) -> f32 {
        #[allow(
            clippy::cast_precision_loss,
            reason = "progress bar value; counts are small"
        )]
        let share = |done: usize, total: usize| {
            if total == 0 {
                1.0
            } else {
                (done as f32 / total as f32).min(1.0)
            }
        };
        match self.phase {
            ScanPhase::Discovering => share(self.folders_searched, self.folders),
            ScanPhase::Scanning => share(self.scanned, self.candidates),
            ScanPhase::Retrying => share(self.scanned, self.retries),
            ScanPhase::Finished | ScanPhase::Cancelled | ScanPhase::Failed => 1.0,
        }
    }

    /// One line for a status bar (English; the application may build its own from the fields).
    pub fn status_line(&self) -> String {
        let plural =
            |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        let name = self
            .current
            .as_deref()
            .map(|p| display_name(&p.to_string_lossy()))
            .unwrap_or_default();
        let counts = format!(
            "{} found, {} skipped",
            plural(self.plugins_found, "plug-in", "plug-ins"),
            self.skipped
        );
        let totals = format!(
            "{} in {}, {} skipped",
            plural(self.plugins_found, "plug-in", "plug-ins"),
            plural(self.valid_files, "file", "files"),
            self.skipped
        );
        match self.phase {
            ScanPhase::Discovering => format!(
                "Looking for plug-ins: folder {} of {}, {} so far",
                (self.folders_searched + 1).min(self.folders.max(1)),
                self.folders.max(1),
                plural(self.candidates, "candidate", "candidates")
            ),
            ScanPhase::Scanning => format!(
                "Scanning {} of {}: {name} ({counts})",
                (self.scanned + 1).min(self.candidates.max(1)),
                self.candidates
            ),
            ScanPhase::Retrying => format!(
                "Retrying slow plug-in {} of {}: {name} ({counts})",
                (self.scanned + 1).min(self.retries.max(1)),
                self.retries
            ),
            ScanPhase::Finished if self.candidates == 0 => format!(
                "Scan finished: no plug-ins found in {}",
                plural(self.folders, "folder", "folders")
            ),
            ScanPhase::Finished => format!("Scan finished: {totals}"),
            ScanPhase::Cancelled => format!("Scan cancelled: {totals}"),
            ScanPhase::Failed => match &self.failure {
                Some(reason) => format!("Scan stopped: {reason} ({totals})"),
                None => format!("Scan stopped unexpectedly: {totals}"),
            },
        }
    }

    /// [`ScanProgress::status_line`] with what `activity` adds, at the time `now`: the format
    /// (`Scanning 3 of 40: Name [VST3]`), `Still scanning Name [VST3]... 12 s` once one file
    /// has taken [`STILL_SCANNING_AFTER`], the worker sub-step ("waiting for a free scan
    /// worker"), the folder walk's detail while discovering, and a saving step at the end.
    pub fn status_line_at(&self, activity: &ScanActivity, now: Instant) -> String {
        let base = self.status_line();
        if self.is_done() {
            return base;
        }
        if let Some(detail) = &activity.detail
            && (self.phase == ScanPhase::Discovering || activity.in_flight.is_empty())
        {
            return format!("{base}: {detail}");
        }
        let Some(file) = activity.oldest() else {
            return base;
        };
        let name = display_name(&file.path.to_string_lossy());
        let format = crate::legacy::format_name(file.format);
        let waited = now.saturating_duration_since(file.started);
        match file.step {
            WorkerStep::Running if waited >= STILL_SCANNING_AFTER => {
                let counts = format!("{} found, {} skipped", self.plugins_found, self.skipped);
                let (done, total) = match self.phase {
                    ScanPhase::Retrying => (self.scanned, self.retries),
                    _ => (self.scanned, self.candidates),
                };
                format!(
                    "Still scanning {name} [{format}]... {} s ({done} of {total} done, {counts})",
                    waited.as_secs()
                )
            }
            WorkerStep::Running => {
                let (verb, done, total) = match self.phase {
                    ScanPhase::Retrying => ("Retrying slow plug-in", self.scanned, self.retries),
                    _ => ("Scanning", self.scanned, self.candidates),
                };
                format!(
                    "{verb} {} of {total}: {name} [{format}] ({} found, {} skipped)",
                    (done + 1).min(total.max(1)),
                    self.plugins_found,
                    self.skipped
                )
            }
            step => format!(
                "{name} [{format}]: {}... {} s",
                step.label(),
                waited.as_secs()
            ),
        }
    }
}

impl Default for ScanProgress {
    /// A scan of no folders that has not started yet.
    fn default() -> Self {
        Self::new(0)
    }
}

/// A file whose scan is under way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InFlight {
    /// The candidate.
    pub path: PathBuf,
    /// Its format.
    pub format: PluginFormatKind,
    /// When the scan took it up (before any wait for a worker).
    pub started: Instant,
    /// What its scan is doing.
    pub step: WorkerStep,
    /// Time in that step at the last event (the worker's time on the watchdog clock for
    /// [`WorkerStep::Running`]). For a live count use `Instant::now() - started`.
    pub step_elapsed: Duration,
}

/// The last file that finished, in the order files finish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastResult {
    /// The candidate.
    pub path: PathBuf,
    /// Its format.
    pub format: PluginFormatKind,
    /// Its result.
    pub status: ScanStatus,
    /// The scanner's detail (for example why it was skipped).
    pub detail: String,
    /// Plug-in types it gave.
    pub plugins: usize,
}

/// What a scan is doing right now, beside the counts of [`ScanProgress`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanActivity {
    /// Format of the file shown (the oldest in flight), or of the folder walk.
    pub format: Option<PluginFormatKind>,
    /// When the file shown started (the oldest in flight). `None` between files.
    pub current_started: Option<Instant>,
    /// The sub-step that is not a file's, in English: the folder walk ("Searching ... for VST3
    /// plug-ins, 320 entries looked at"), loading or saving the scan cache, ending
    /// the workers after a cancel. `None` while files are scanned.
    pub detail: Option<String>,
    /// The last file that finished, in finishing order.
    pub last_result: Option<LastResult>,
    /// Every file under way, oldest first.
    pub in_flight: Vec<InFlight>,
    /// Events so far; grows with every change, heartbeats included.
    pub events: u64,
}

impl ScanActivity {
    /// The file that has been under way longest.
    pub fn oldest(&self) -> Option<&InFlight> {
        self.in_flight.first()
    }
}

/// The result of one candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedFile {
    /// The candidate.
    pub path: PathBuf,
    /// Its format.
    pub format: PluginFormatKind,
    /// What the scanner said (after the retry pass, the retry's result).
    pub outcome: ScanOutcome,
}

/// What a finished scan hands back.
#[derive(Debug, Clone)]
pub struct ScanSummary {
    /// Every candidate with its outcome, in scan order. Feed the valid ones' types and the
    /// `blacklist` flags to the catalogue.
    pub files: Vec<ScannedFile>,
    /// The redacted report (`plugin_scan_report.log`).
    pub report: ScanReport,
    /// The final progress (phase [`ScanPhase::Finished`] or [`ScanPhase::Cancelled`]).
    pub progress: ScanProgress,
    /// Wall time of the scan.
    pub elapsed: Duration,
}

/// Called after every progress change, on the scan thread or one of its worker threads (never
/// two calls at once). Keep it short: post to the UI.
pub type ProgressCallback = Box<dyn Fn(&ScanProgress) + Send>;

/// Called on the scan thread with every file's result as soon as it is known, while the scan
/// goes on: once per candidate in the first pass, in scan order, and once more for a file whose
/// second attempt (the slow retry) replaced its first result. A file that crashed or hung its
/// worker is delivered like any other, after the files before it. Keep it short.
pub type FileCallback = Box<dyn Fn(&ScannedFile) + Send>;

/// Called with the counts and the activity after every change, heartbeats included (about
/// every [`super::HEARTBEAT`] while a file is slow), like [`ProgressCallback`]. Keep it short.
pub type ActivityCallback = Box<dyn Fn(&ScanProgress, &ScanActivity) + Send>;

/// The callbacks of [`ScanJob::start_watched`]; all optional.
#[derive(Default)]
pub struct ScanCallbacks {
    /// The counts after every change.
    pub progress: Option<ProgressCallback>,
    /// The counts and the activity after every change.
    pub activity: Option<ActivityCallback>,
    /// Every file's result (see [`FileCallback`]).
    pub file: Option<FileCallback>,
}

impl std::fmt::Debug for ScanCallbacks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScanCallbacks")
            .field("progress", &self.progress.is_some())
            .field("activity", &self.activity.is_some())
            .field("file", &self.file.is_some())
            .finish()
    }
}

struct State {
    progress: ScanProgress,
    activity: ScanActivity,
}

struct Shared {
    state: Mutex<State>,
    cancel: AtomicBool,
}

impl Shared {
    fn new(folders: usize) -> Self {
        Self {
            state: Mutex::new(State {
                progress: ScanProgress::new(folders),
                activity: ScanActivity::default(),
            }),
            cancel: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A scan running on its own thread.
pub struct ScanJob {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    /// The scan thread's result, set just before the thread returns.
    summary: Arc<Mutex<Option<ScanSummary>>>,
}

/// How long dropping a running [`ScanJob`] waits for the cancelled scan thread before handing
/// it to [`LATE_SCANS`]. Cancelling kills the running worker, so the thread normally ends well
/// within this; a worker stuck in the system may not.
const DROP_JOIN_LIMIT: Duration = Duration::from_millis(250);

/// Scan threads still running when their [`ScanJob`] was dropped: kept, joined on the
/// next start and the next drop once they have returned.
static LATE_SCANS: hyperion_rt::thread::LateJoins = hyperion_rt::thread::LateJoins::new();

impl std::fmt::Debug for ScanJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScanJob")
            .field("progress", &self.shared.lock().progress)
            .finish_non_exhaustive()
    }
}

impl ScanJob {
    /// Starts the scan and returns at once. Fails when the worker executable of `scanner` is
    /// missing (every file would otherwise be reported as failed) or the thread cannot start.
    pub fn start(
        scanner: IsolatedScanner,
        plan: ScanPlan,
        on_progress: Option<ProgressCallback>,
    ) -> io::Result<Self> {
        Self::start_with_files(scanner, plan, on_progress, None)
    }

    /// [`ScanJob::start`] that also hands every file's result to `on_file` while the scan runs
    /// (see [`FileCallback`]), so the caller can save its catalogue after each file instead of
    /// only at the end. The summary of [`ScanJob::join`] still has every file.
    pub fn start_with_files(
        scanner: IsolatedScanner,
        plan: ScanPlan,
        on_progress: Option<ProgressCallback>,
        on_file: Option<FileCallback>,
    ) -> io::Result<Self> {
        Self::start_watched(
            scanner,
            plan,
            ScanCallbacks {
                progress: on_progress,
                activity: None,
                file: on_file,
            },
        )
    }

    /// [`ScanJob::start_with_files`] with every callback, the activity one included. The scan
    /// cache is loaded on the scan thread, never on the caller's.
    pub fn start_watched(
        scanner: IsolatedScanner,
        plan: ScanPlan,
        callbacks: ScanCallbacks,
    ) -> io::Result<Self> {
        if !scanner.worker.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("plug-in scan worker {} not found", scanner.worker.display()),
            ));
        }
        let shared = Arc::new(Shared::new(plan.folders.len()));
        let run = Run {
            scanner: scanner.with_probe(plan.probe),
            plan,
            shared: Arc::clone(&shared),
            callbacks: Mutex::new((callbacks.progress, callbacks.activity)),
            on_file: callbacks.file.map(Mutex::new),
            cache: Mutex::new(ScanCache::default()),
        };
        LATE_SCANS.join_ended();
        let summary = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&summary);
        let thread = std::thread::Builder::new()
            .name("Hyperion plug-in scan".to_owned())
            .spawn(move || {
                let result = run.run();
                *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
            })?;
        Ok(Self {
            shared,
            thread: Some(thread),
            summary,
        })
    }

    /// The current progress.
    pub fn progress(&self) -> ScanProgress {
        self.shared.lock().progress.clone()
    }

    /// What the scan is doing right now.
    pub fn activity(&self) -> ScanActivity {
        self.shared.lock().activity.clone()
    }

    /// `true` once the scan has ended.
    pub fn is_done(&self) -> bool {
        self.shared.lock().progress.is_done()
    }

    /// Asks the scan to stop: the running worker is killed and the scan ends as
    /// [`ScanPhase::Cancelled`] with what it has. Returns at once. Workers that had answered
    /// and were still tearing their plug-in down get [`CANCEL_WAIT`](super::CANCEL_WAIT) and
    /// are then ended too. (After a scan that finished, such workers are left to finish: see
    /// [`IsolatedScanner::reaper`].)
    pub fn cancel(&self) {
        self.shared.cancel.store(true, Ordering::Release);
    }

    /// How many scan threads of dropped jobs are still running; joins the ones that have ended.
    pub fn late_threads() -> usize {
        LATE_SCANS.join_ended()
    }

    /// Waits for the end and returns the results; `None` when the scan thread died (the
    /// progress then reads [`ScanPhase::Failed`]). Call when [`ScanJob::is_done`], or after
    /// [`ScanJob::cancel`], to avoid waiting on the UI thread.
    pub fn join(mut self) -> Option<ScanSummary> {
        self.thread.take()?.join().ok()?;
        self.summary
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

impl Drop for ScanJob {
    /// A dropped job stops scanning and waits up to [`DROP_JOIN_LIMIT`] for the thread; one
    /// still running then is kept in [`LATE_SCANS`] and joined once it has returned.
    fn drop(&mut self) {
        self.cancel();
        let Some(thread) = self.thread.take() else {
            return;
        };
        let deadline = Instant::now() + DROP_JOIN_LIMIT;
        while !thread.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if thread.is_finished() {
            let _ = thread.join();
        } else {
            LATE_SCANS.keep(thread);
        }
        LATE_SCANS.join_ended();
    }
}

/// Marks the progress as failed if the scan thread unwinds before it finished.
struct FailGuard(Arc<Shared>);

impl Drop for FailGuard {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        if !state.progress.is_done() {
            state.progress.phase = ScanPhase::Failed;
            state.progress.current = None;
            state.activity.in_flight.clear();
            state.activity.detail = None;
        }
    }
}

struct Run {
    scanner: IsolatedScanner,
    plan: ScanPlan,
    shared: Arc<Shared>,
    /// Behind locks so that the first pass can share the run with its worker threads; one lock
    /// for both so that they are never called at the same time.
    callbacks: Mutex<(Option<ProgressCallback>, Option<ActivityCallback>)>,
    on_file: Option<Mutex<FileCallback>>,
    cache: Mutex<ScanCache>,
}

impl Run {
    fn cache(&self) -> MutexGuard<'_, ScanCache> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes the cache file when the plan has one and the cache changed; says so first.
    fn save_cache(&self) {
        if let Some(file) = &self.plan.cache {
            self.update_all(|_, a| a.detail = Some("Saving the scan cache".to_owned()));
            // A cache that cannot be written only costs the next scan its shortcut.
            let _ = self.cache().save(file);
            self.update_all(|_, a| a.detail = None);
        }
    }

    /// Loads the cache file of the plan, on the scan thread. A refresh loads it too and only
    /// skips its lookups: its results merge into the loaded entries, so the files it does not
    /// scan keep their quarantine reasons and load times when the cache is written back.
    fn load_cache(&self) {
        if let Some(file) = &self.plan.cache {
            self.update_all(|_, a| a.detail = Some("Loading the scan cache".to_owned()));
            let loaded = ScanCache::load(file);
            *self.cache() = loaded;
            self.update_all(|_, a| a.detail = None);
        }
    }

    /// `true` when the entries of `format` come from a metadata-only probe.
    fn probed(&self, format: PluginFormatKind) -> bool {
        self.plan.probe && format == PluginFormatKind::Vst3
    }

    /// Puts a scanned file's result in the cache: the types of a valid one, the reason of a
    /// failed one (a timeout or "not loadable" only from the last attempt: a first-pass one is
    /// retried in this scan). Returns `true` when the cache changed.
    fn remember(
        &self,
        path: &Path,
        format: PluginFormatKind,
        stamp: Option<FileStamp>,
        outcome: &ScanOutcome,
        last_attempt: bool,
    ) -> bool {
        if self.plan.cache.is_none() {
            return false;
        }
        let Some(stamp) = stamp else {
            self.cache().forget(path, format);
            return false;
        };
        match outcome.status {
            ScanStatus::Valid if outcome.is_sandbox_only() => {
                let mut cache = self.cache();
                cache.store_sandbox_only(path, format, stamp, &outcome.types);
                if let Some(load) = super::last_module_load(path) {
                    cache.set_load_time(path, format, load);
                }
            }
            ScanStatus::Valid => {
                let mut cache = self.cache();
                cache.store(path, format, stamp, self.probed(format), &outcome.types);
                if let Some(load) = super::last_module_load(path) {
                    cache.set_load_time(path, format, load);
                }
            }
            ScanStatus::Cancelled | ScanStatus::WorkerUnavailable => return false,
            ScanStatus::TimedOut if !last_attempt => return false,
            ScanStatus::MissingDependency if !last_attempt && slow_not_loadable(outcome) => {
                return false;
            }
            status => {
                let slow = status == ScanStatus::TimedOut;
                self.cache()
                    .store_failure(path, format, stamp, &outcome.detail, slow);
            }
        }
        true
    }

    /// Hands a file's result to the file callback.
    fn deliver(&self, file: &ScannedFile) {
        if let Some(callback) = &self.on_file {
            (callback.lock().unwrap_or_else(PoisonError::into_inner))(file);
        }
    }

    fn cancelled(&self) -> bool {
        self.shared.cancel.load(Ordering::Acquire)
    }

    /// Applies `change` to the progress and tells the callbacks.
    fn update(&self, change: impl FnOnce(&mut ScanProgress)) {
        self.update_all(|p, _| change(p));
    }

    /// Applies `change` to the progress and the activity and tells the callbacks. The file
    /// shown ([`ScanProgress::current`], [`ScanActivity::current_started`]) is the oldest one
    /// in flight while there is one.
    fn update_all(&self, change: impl FnOnce(&mut ScanProgress, &mut ScanActivity)) {
        // The callbacks' lock is taken first so that the snapshots reach them in order.
        let callbacks = self
            .callbacks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (progress, activity) = {
            let mut state = self.shared.lock();
            let State { progress, activity } = &mut *state;
            change(progress, activity);
            activity.events += 1;
            if let Some(file) = activity.in_flight.first() {
                progress.current = Some(file.path.clone());
                activity.format = Some(file.format);
                activity.current_started = Some(file.started);
            } else if progress.phase != ScanPhase::Discovering {
                activity.current_started = None;
            }
            (progress.clone(), activity.clone())
        };
        if let Some(callback) = &callbacks.0 {
            callback(&progress);
        }
        if let Some(callback) = &callbacks.1 {
            callback(&progress, &activity);
        }
    }

    /// Puts a file in flight.
    fn take_up(&self, path: &Path, format: PluginFormatKind) {
        self.update_all(|_, a| {
            a.detail = None;
            a.in_flight.push(InFlight {
                path: path.to_path_buf(),
                format,
                started: Instant::now(),
                step: WorkerStep::Running,
                step_elapsed: Duration::ZERO,
            });
        });
    }

    /// Records a step of a file in flight.
    fn step(&self, path: &Path, format: PluginFormatKind, step: WorkerStep, elapsed: Duration) {
        self.update_all(|_, a| {
            if let Some(file) = a
                .in_flight
                .iter_mut()
                .find(|f| f.format == format && f.path == path)
            {
                file.step = step;
                file.step_elapsed = elapsed;
            }
        });
    }

    /// Takes a finished file out of flight and, unless it was not scanned (cancelled, no
    /// worker), counts it and shows it as the last result. `before`: a first result the retry
    /// replaces.
    fn finish(
        &self,
        path: &Path,
        format: PluginFormatKind,
        outcome: &ScanOutcome,
        before: Option<&ScanOutcome>,
    ) {
        let scanned = !matches!(
            outcome.status,
            ScanStatus::Cancelled | ScanStatus::WorkerUnavailable
        );
        self.update_all(|p, a| {
            if let Some(at) = a
                .in_flight
                .iter()
                .position(|f| f.format == format && f.path == path)
            {
                a.in_flight.remove(at);
            }
            if scanned {
                p.scanned += 1;
                if let Some(before) = before {
                    uncount(p, before);
                }
                count(p, outcome, 1);
                a.last_result = Some(LastResult {
                    path: path.to_path_buf(),
                    format,
                    status: outcome.status,
                    detail: outcome.detail.clone(),
                    plugins: outcome.types.len(),
                });
            }
        });
    }

    fn is_quarantined(&self, candidate: &Path) -> bool {
        let text = candidate.to_string_lossy();
        self.plan
            .quarantined
            .iter()
            .any(|q| q.eq_ignore_ascii_case(&text))
    }

    /// Takes a file out of flight without counting it (its first attempt timed out and it
    /// waits for the long queue); it counts as a retry.
    fn set_aside(&self, path: &Path, format: PluginFormatKind) {
        self.update_all(|p, a| {
            p.retries += 1;
            if let Some(at) = a
                .in_flight
                .iter()
                .position(|f| f.format == format && f.path == path)
            {
                a.in_flight.remove(at);
            }
        });
    }

    /// `true` when [`Run::scan_one`] answers `path` without a worker (quarantine list, known
    /// slow, unchanged in the cache).
    fn answered_without_worker(&self, path: &Path, format: PluginFormatKind) -> bool {
        if self.is_quarantined(path) {
            return true;
        }
        if self.plan.cache.is_none() || self.plan.refresh {
            return false;
        }
        let stamp = FileStamp::of(path, format);
        let cache = self.cache();
        cache
            .failure(path, format, stamp)
            .is_some_and(|known| known.still_slow)
            || stamp.is_some_and(|s| cache.lookup(path, format, s, self.probed(format)).is_some())
    }

    /// Waits (at most [`ALONE_WAIT`], or until the scan is cancelled) until no other worker of
    /// this scanner is running or tearing down, so that the next attempt runs alone.
    fn wait_alone(&self) {
        let reaper = self.scanner.reaper();
        let started = Instant::now();
        self.update_all(|_, a| {
            a.detail = Some("Waiting for the other plug-in workers to close".to_owned());
        });
        while reaper.running() + reaper.lingering() > 0
            && !self.cancelled()
            && started.elapsed() < ALONE_WAIT
        {
            std::thread::sleep(Duration::from_millis(50));
        }
        self.update_all(|_, a| a.detail = None);
    }

    /// Puts the final result of a retried file in the cache (its reason when it failed).
    fn remember_final(&self, path: &Path, format: PluginFormatKind, outcome: &ScanOutcome) {
        let stamp = self
            .plan
            .cache
            .as_ref()
            .and_then(|_| FileStamp::of(path, format));
        self.remember(path, format, stamp, outcome, true);
    }

    /// The scanner of the long attempts: the plan's retry watchdog.
    fn long_scanner(&self) -> IsolatedScanner {
        let timeout = self.plan.retry_timeout.unwrap_or(SLOW_RETRY_TIMEOUT);
        self.scanner
            .clone()
            .with_timeouts(timeout, self.scanner.container_timeout.max(timeout))
    }

    fn discover(&self) -> Vec<(PathBuf, PluginFormatKind)> {
        let mut candidates = Vec::new();
        for folder in &self.plan.folders {
            if self.cancelled() {
                break;
            }
            self.update(|p| p.current = Some(folder.clone()));
            for &format in &self.plan.formats {
                let searching = format!(
                    "Searching {} for {} plug-ins",
                    folder.display(),
                    crate::legacy::format_name(format)
                );
                let begun = Instant::now();
                self.update_all(|_, a| {
                    a.format = Some(format);
                    a.current_started = Some(begun);
                    a.detail = Some(searching.clone());
                });
                // An event every few entries and at least every heartbeat, so that a large or
                // slow (network) folder never looks stuck.
                let (entries, last) = (Cell::new(0usize), Cell::new(begun));
                let found =
                    folders::find_candidates_while(std::slice::from_ref(folder), format, &|| {
                        let seen = entries.get() + 1;
                        entries.set(seen);
                        if seen % WALK_EVENT_EVERY == 0 || last.get().elapsed() >= HEARTBEAT {
                            last.set(Instant::now());
                            self.update_all(|_, a| {
                                a.detail = Some(format!("{searching}, {seen} entries looked at"));
                            });
                        }
                        !self.cancelled()
                    });
                for path in found {
                    if !candidates.iter().any(|(p, f)| *f == format && *p == path) {
                        candidates.push((path, format));
                    }
                }
            }
            let count = candidates.len();
            self.update(|p| {
                p.folders_searched += 1;
                p.candidates = count;
            });
        }
        for (path, format) in &self.plan.files {
            if !candidates.iter().any(|(p, f)| f == format && p == path) {
                candidates.push((path.clone(), *format));
            }
        }
        let count = candidates.len();
        self.update_all(|p, a| {
            p.candidates = count;
            a.detail = None;
        });
        candidates
    }

    /// Scans one candidate, or answers from the quarantine list or the cache. `last_attempt`:
    /// a timeout will not be retried in this scan. The second value is `true` when the result
    /// changed the cache.
    fn scan_one(
        &self,
        scanner: &IsolatedScanner,
        path: &Path,
        format: PluginFormatKind,
        last_attempt: bool,
    ) -> (ScanOutcome, bool) {
        let on_step = |step: WorkerStep, elapsed: Duration| self.step(path, format, step, elapsed);
        let stamp = self
            .plan
            .cache
            .as_ref()
            .and_then(|_| FileStamp::of(path, format));
        if self.is_quarantined(path) {
            // The catalogue's blacklist is a list of paths; the reason is in the cache.
            let detail = match self.cache().failure(path, format, stamp) {
                Some(known) => format!("{QUARANTINED_DETAIL} ({}); not scanned", known.detail),
                None => format!("{QUARANTINED_DETAIL}; not scanned"),
            };
            let outcome = ScanOutcome {
                status: ScanStatus::Crashed,
                types: Vec::new(),
                blacklist: true,
                detail,
                duration: Duration::ZERO,
                exit_code: None,
            };
            return (outcome, false);
        }
        let known_slow = !self.plan.refresh
            && self
                .cache()
                .failure(path, format, stamp)
                .is_some_and(|known| known.still_slow);
        if known_slow {
            let outcome = ScanOutcome {
                status: ScanStatus::TimedOut,
                types: Vec::new(),
                blacklist: false,
                detail: KNOWN_SLOW_DETAIL.to_owned(),
                duration: Duration::ZERO,
                exit_code: None,
            };
            return (outcome, false);
        }
        if let Some(stamp) = stamp
            && !self.plan.refresh
        {
            let started = Instant::now();
            let known = self
                .cache()
                .lookup(path, format, stamp, self.probed(format))
                .map(<[_]>::to_vec);
            if let Some(types) = known {
                let sandbox_only = self.cache().is_sandbox_only(path, format, stamp);
                let outcome = ScanOutcome {
                    status: ScanStatus::Valid,
                    detail: format!(
                        "{}{} {} type(s) kept from the last scan; file unchanged",
                        if sandbox_only {
                            super::SANDBOX_ONLY_PREFIX
                        } else {
                            ""
                        },
                        types.len(),
                        crate::legacy::format_name(format)
                    ),
                    types,
                    blacklist: false,
                    duration: started.elapsed(),
                    exit_code: None,
                };
                return (outcome, false);
            }
        }
        let outcome = scanner.scan_file_watched(path, format, &self.shared.cancel, &on_step);
        let added = self.remember(path, format, stamp, &outcome, last_attempt);
        (outcome, added)
    }

    /// The first pass: every candidate through [`Run::scan_one`], [`ScanPlan::jobs`] at a time,
    /// in the order of [`Schedule`] (vendor rule; with [`ScanPlan::retry_timeout`] a timed-out
    /// file goes on to a long attempt in the same pass, and files the cache knows as slow start
    /// long). Results are counted as they finish and reported and delivered in candidate order
    /// whatever order the workers finish in. Returns why the scan cannot go on, if so.
    fn first_pass(
        &self,
        candidates: &[(PathBuf, PluginFormatKind)],
        report: &mut ScanReport,
        files: &mut Vec<ScannedFile>,
    ) -> Option<String> {
        let jobs = self
            .plan
            .jobs
            .clamp(1, MAX_JOBS)
            .min(candidates.len().max(1));
        let last_attempt = self.plan.retry_timeout.is_none();
        let long_scanner = self.long_scanner();
        self.update_all(|_, a| a.detail = Some("Ordering the plug-ins by vendor".to_owned()));
        let mut vendors = Vec::with_capacity(candidates.len());
        let mut long_first = Vec::with_capacity(candidates.len());
        for (path, format) in candidates {
            if self.cancelled() {
                break;
            }
            let worker = !self.answered_without_worker(path, *format);
            vendors.push(
                worker
                    .then(|| schedule::vendor_key(path, *format, &self.plan.folders))
                    .flatten(),
            );
            long_first.push(
                worker
                    && !last_attempt
                    && self.plan.cache.is_some()
                    && self.cache().needs_long(path, *format),
            );
        }
        vendors.resize(candidates.len(), None);
        self.update_all(|_, a| a.detail = None);
        let schedule = Schedule::new(vendors, &long_first);
        let stop = AtomicBool::new(false);
        let mut failure = None;
        let (done, results) = std::sync::mpsc::channel::<(usize, ScanOutcome, bool)>();
        std::thread::scope(|scope| {
            for _ in 0..jobs {
                let done = done.clone();
                let (schedule, stop, long_scanner) = (&schedule, &stop, &long_scanner);
                scope.spawn(move || {
                    let stopping = || self.cancelled() || stop.load(Ordering::Acquire);
                    let long_cap = || schedule::long_jobs(jobs);
                    while let Some(task) = schedule.next(&stopping, &long_cap) {
                        let running = schedule::Running::new(schedule, task);
                        let (path, format) = &candidates[task.index];
                        self.take_up(path, *format);
                        let (outcome, added) = if task.long {
                            self.scan_one(long_scanner, path, *format, true)
                        } else {
                            self.scan_one(&self.scanner, path, *format, last_attempt)
                        };
                        if !task.long
                            && !last_attempt
                            && outcome.status == ScanStatus::TimedOut
                            && outcome.detail != KNOWN_SLOW_DETAIL
                        {
                            // Not counted yet: its long attempt gives its result.
                            self.set_aside(path, *format);
                            running.hand_over();
                            continue;
                        }
                        if task.long && self.plan.cache.is_some() {
                            self.cache().mark_long(path, *format);
                        }
                        if matches!(
                            outcome.status,
                            ScanStatus::Cancelled | ScanStatus::WorkerUnavailable
                        ) {
                            stop.store(true, Ordering::Release);
                        }
                        // Counted as soon as it is known, whatever the order (a slow file
                        // does not hold the count of the files after it).
                        self.finish(path, *format, &outcome, None);
                        drop(running);
                        if done
                            .send((task.index, outcome, added || task.long))
                            .is_err()
                        {
                            break;
                        }
                    }
                });
            }
            drop(done);

            // Report, summary and file callback in candidate order.
            let mut unsaved = 0usize;
            let mut handle = |index: usize, outcome: ScanOutcome, added: bool| {
                let (path, format) = candidates[index].clone();
                if outcome.status == ScanStatus::Cancelled {
                    // Not scanned; the files that finished before the stop still count.
                    return;
                }
                if outcome.status == ScanStatus::WorkerUnavailable {
                    // The worker is gone; every other file would end the same way. The first
                    // such file is in the report but in no count: it was not scanned.
                    stop.store(true, Ordering::Release);
                    if failure.is_none() {
                        report.record_outcome(&path.to_string_lossy(), &outcome);
                        failure = Some(outcome.detail.clone());
                        files.push(ScannedFile {
                            path,
                            format,
                            outcome,
                        });
                    }
                    return;
                }
                report.record_outcome(&path.to_string_lossy(), &outcome);
                let file = ScannedFile {
                    path,
                    format,
                    outcome,
                };
                self.deliver(&file);
                files.push(file);
                unsaved += usize::from(added);
                if unsaved >= CACHE_SAVE_EVERY {
                    unsaved = 0;
                    self.save_cache();
                }
            };
            let mut waiting: BTreeMap<usize, (ScanOutcome, bool)> = BTreeMap::new();
            let mut handled = 0usize;
            for (index, outcome, added) in results {
                waiting.insert(index, (outcome, added));
                while let Some((outcome, added)) = waiting.remove(&handled) {
                    handle(handled, outcome, added);
                    handled += 1;
                }
            }
            // A stopped scan leaves gaps (files never started); the rest in candidate order.
            for (index, (outcome, added)) in waiting {
                handle(index, outcome, added);
            }
        });
        self.save_cache();
        failure
    }

    /// The files that get a second attempt, one at a time (timeouts had theirs in the first
    /// pass): those that crashed their worker in this scan (in a sandboxed, metadata-only worker
    /// with the long watchdog, with [`ScanPlan::sandbox_rescan`]). A crashed file whose
    /// sandboxed rescan only timed out gets one more long attempt with no other worker running
    /// before it is quarantined: one crash and a timeout can be load contention. The detail of
    /// a file quarantined here starts with [`QUARANTINE_REASON`] and says why.
    /// A file with no loadable type that took a while to say so ([`slow_not_loadable`]) gets
    /// one more attempt too, under the same [`ScanPlan::retry_timeout`]: a plug-in whose licence
    /// or content check fails while several workers load at once on a cold disk loads on its
    /// own, and must not be missing after the first scan.
    fn second_pass(&self, report: &mut ScanReport, files: &mut [ScannedFile]) {
        let not_loadable =
            |f: &ScannedFile| self.plan.retry_timeout.is_some() && slow_not_loadable(&f.outcome);
        let crashed = |f: &ScannedFile| {
            self.plan.sandbox_rescan
                && f.outcome.status == ScanStatus::Crashed
                && f.outcome.blacklist
                && !f.outcome.detail.starts_with(QUARANTINED_DETAIL)
        };
        let again: Vec<usize> = files
            .iter()
            .enumerate()
            .filter(|(_, f)| not_loadable(f) || crashed(f))
            .map(|(i, _)| i)
            .collect();
        if again.is_empty() {
            return;
        }
        let retry = self.long_scanner();
        let sandboxed = retry.for_sandbox_rescan();
        self.update(|p| {
            p.phase = ScanPhase::Retrying;
            // The long attempts of the first pass are retries already done.
            p.scanned = p.retries;
            p.retries += again.len();
            p.current = None;
        });
        for index in again {
            if self.cancelled() {
                break;
            }
            let (path, format) = (files[index].path.clone(), files[index].format);
            let before = files[index].outcome.clone();
            let rescan = crashed(&files[index]);
            if rescan {
                // Workers of the first pass may still be tearing down; some plug-ins crash when
                // another process of theirs starts or ends at the same time (two
                // module inits at once, 0xC0000374), so the rescan starts alone.
                self.wait_alone();
                if self.cancelled() {
                    break;
                }
            }
            self.take_up(&path, format);
            let (mut outcome, _) = if rescan {
                self.scan_one(&sandboxed, &path, format, true)
            } else {
                self.scan_one(&retry, &path, format, true)
            };
            if rescan && outcome.status == ScanStatus::TimedOut {
                outcome = self.alone_attempt(&path, format, &retry, &before, &outcome);
            } else if rescan
                && outcome.status != ScanStatus::Valid
                && outcome.status != ScanStatus::Cancelled
            {
                // Still quarantined, with both reasons.
                let mut kept = before.clone();
                kept.detail = format!(
                    "{QUARANTINE_REASON}: crashed its worker ({}); a sandboxed rescan failed \
                     too ({})",
                    before.detail, outcome.detail
                );
                self.remember_final(&path, format, &kept);
                outcome = kept;
            }
            self.finish(&path, format, &outcome, Some(&before));
            if outcome.status == ScanStatus::Cancelled {
                break;
            }
            report.record_outcome(&path.to_string_lossy(), &outcome);
            files[index].outcome = outcome;
            self.deliver(&files[index]);
        }
    }

    /// The last attempt of a file that crashed its worker and then timed out in a sandboxed
    /// rescan: alone, out of the sandbox, with the container watchdog ([`super::CONTAINER_TIMEOUT`]). A second crash quarantines it; a
    /// timeout leaves it retryable (one crash is not enough evidence); a type list is kept.
    fn alone_attempt(
        &self,
        path: &Path,
        format: PluginFormatKind,
        retry: &IsolatedScanner,
        before: &ScanOutcome,
        rescan: &ScanOutcome,
    ) -> ScanOutcome {
        self.wait_alone();
        if self.cancelled() {
            return rescan.clone();
        }
        if self.plan.cache.is_some() {
            // The rescan's timeout is in the cache as "slow"; this attempt must still run.
            self.cache().forget(path, format);
        }
        // Alone and rare: the container watchdog (installed plug-ins have been measured at
        // 346 s for their module load alone).
        let lone_timeout = retry.timeout.max(super::CONTAINER_TIMEOUT);
        let lone_scanner = retry
            .clone()
            .with_timeouts(lone_timeout, retry.container_timeout.max(lone_timeout));
        let (lone, _) = self.scan_one(&lone_scanner, path, format, true);
        let outcome = after_lone_attempt(before, rescan, lone);
        if outcome.status != ScanStatus::Cancelled {
            self.remember_final(path, format, &outcome);
        }
        outcome
    }

    fn run(self) -> ScanSummary {
        let started = Instant::now();
        let guard = FailGuard(Arc::clone(&self.shared));
        let mut report = match &self.plan.home {
            Some(home) => ScanReport::with_home(Some(home.clone())),
            None => ScanReport::new(),
        };
        let mut files: Vec<ScannedFile> = Vec::new();
        let mut failure: Option<String> = None;

        self.load_cache();
        let candidates = self.discover();
        if !self.cancelled() {
            self.update(|p| {
                p.phase = ScanPhase::Scanning;
                p.current = None;
            });
            failure = self.first_pass(&candidates, &mut report, &mut files);
        }

        if !self.cancelled() && failure.is_none() {
            self.second_pass(&mut report, &mut files);
        }

        self.save_cache();
        let cancelled = self.cancelled();
        if cancelled {
            // A scan that was stopped (or dropped) does not leave workers behind for long.
            self.update_all(|_, a| {
                a.detail = Some("Ending the remaining scan workers".to_owned());
            });
            self.scanner.reaper().end_all(super::CANCEL_WAIT);
        }
        self.update_all(|p, a| {
            p.phase = if cancelled {
                ScanPhase::Cancelled
            } else if failure.is_some() {
                ScanPhase::Failed
            } else {
                ScanPhase::Finished
            };
            p.failure = failure;
            p.current = None;
            a.in_flight.clear();
            a.detail = None;
            a.current_started = None;
            a.format = None;
        });
        drop(guard);
        ScanSummary {
            files,
            report,
            progress: self.shared.lock().progress.clone(),
            elapsed: started.elapsed(),
        }
    }
}

/// Adds one handled file to the counts.
fn count(progress: &mut ScanProgress, outcome: &ScanOutcome, files: usize) {
    if outcome.status == ScanStatus::Valid {
        progress.valid_files += files;
        progress.plugins_found += outcome.types.len();
    } else {
        progress.skipped += files;
    }
}

/// Takes a file's first result out of the counts before its retry result goes in.
fn uncount(progress: &mut ScanProgress, outcome: &ScanOutcome) {
    if outcome.status == ScanStatus::Valid {
        progress.valid_files = progress.valid_files.saturating_sub(1);
        progress.plugins_found = progress.plugins_found.saturating_sub(outcome.types.len());
    } else {
        progress.skipped = progress.skipped.saturating_sub(1);
    }
}

/// The result of a file that crashed its worker (`before`), timed out in a sandboxed rescan
/// (`rescan`) and then had an attempt alone (`lone`): a type list or a stop as it came; a
/// second crash quarantines, with the three reasons; anything else is not enough evidence and
/// stays retryable, with its history in the detail.
fn after_lone_attempt(
    before: &ScanOutcome,
    rescan: &ScanOutcome,
    lone: ScanOutcome,
) -> ScanOutcome {
    let mut outcome = match lone.status {
        ScanStatus::Valid | ScanStatus::Cancelled => return lone,
        ScanStatus::Crashed => {
            let mut kept = lone.clone();
            kept.blacklist = true;
            kept.detail = format!(
                "{QUARANTINE_REASON}: crashed its worker twice ({}; alone: {}); a \
                 sandboxed rescan timed out ({})",
                before.detail, lone.detail, rescan.detail
            );
            kept
        }
        _ => {
            let mut kept = lone.clone();
            kept.blacklist = false;
            kept.detail = format!(
                "Not quarantined: crashed its worker once ({}), then a sandboxed rescan \
                 timed out ({}) and an attempt alone ended: {}",
                before.detail, rescan.detail, lone.detail
            );
            kept
        }
    };
    outcome.duration = before.duration + rescan.duration + lone.duration;
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(status: ScanStatus, blacklist: bool, detail: &str, secs: u64) -> ScanOutcome {
        ScanOutcome {
            status,
            types: Vec::new(),
            blacklist,
            detail: detail.to_owned(),
            duration: Duration::from_secs(secs),
            exit_code: None,
        }
    }

    #[test]
    fn one_crash_and_timeouts_do_not_quarantine_and_a_second_crash_does() {
        let before = outcome(ScanStatus::Crashed, true, "exit 0xC0000005", 21);
        let rescan = outcome(ScanStatus::TimedOut, false, "300 second watchdog", 300);

        let timed_out = outcome(ScanStatus::TimedOut, false, "300 second watchdog", 300);
        let kept = after_lone_attempt(&before, &rescan, timed_out);
        assert_eq!(kept.status, ScanStatus::TimedOut);
        assert!(!kept.blacklist, "one crash is not enough to quarantine");
        assert!(
            kept.detail
                .starts_with("Not quarantined: crashed its worker once (exit")
        );
        assert_eq!(kept.duration, Duration::from_secs(621));

        let crashed = outcome(ScanStatus::Crashed, true, "exit 0xC0000409", 30);
        let quarantined = after_lone_attempt(&before, &rescan, crashed);
        assert!(quarantined.blacklist);
        assert_eq!(quarantined.status, ScanStatus::Crashed);
        assert!(quarantined.detail.starts_with(QUARANTINE_REASON));
        assert!(
            quarantined
                .detail
                .contains("twice (exit 0xC0000005; alone: exit 0xC0000409)")
        );

        let mut valid = outcome(ScanStatus::Valid, false, "1 VST3 type(s) returned", 280);
        valid.blacklist = false;
        let listed = after_lone_attempt(&before, &rescan, valid.clone());
        assert_eq!(listed, valid);

        let stopped = outcome(ScanStatus::Cancelled, false, "cancelled", 1);
        assert_eq!(
            after_lone_attempt(&before, &rescan, stopped.clone()),
            stopped
        );
    }

    fn progress(phase: ScanPhase) -> ScanProgress {
        ScanProgress {
            phase,
            ..ScanProgress::new(3)
        }
    }

    #[test]
    fn nothing_found_reads_as_finished_not_as_discovering() {
        let mut p = progress(ScanPhase::Discovering);
        assert!(!p.is_done());
        assert_eq!(
            p.status_line(),
            "Looking for plug-ins: folder 1 of 3, 0 candidates so far"
        );
        p.folders_searched = 3;
        p.phase = ScanPhase::Finished;
        assert!(p.is_done());
        assert_eq!(
            p.status_line(),
            "Scan finished: no plug-ins found in 3 folders"
        );
        assert!((p.fraction() - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn status_lines_carry_the_counts() {
        let mut p = progress(ScanPhase::Scanning);
        p.candidates = 4;
        p.scanned = 1;
        p.plugins_found = 5;
        p.valid_files = 1;
        p.current = Some(PathBuf::from("C:/Plugins/Space Verb.vst3"));
        assert_eq!(
            p.status_line(),
            "Scanning 2 of 4: Space Verb (5 plug-ins found, 0 skipped)"
        );
        assert!((p.fraction() - 0.25).abs() < f32::EPSILON);

        p.phase = ScanPhase::Retrying;
        p.retries = 1;
        p.scanned = 0;
        p.skipped = 2;
        assert_eq!(
            p.status_line(),
            "Retrying slow plug-in 1 of 1: Space Verb (5 plug-ins found, 2 skipped)"
        );

        p.phase = ScanPhase::Finished;
        p.current = None;
        assert_eq!(
            p.status_line(),
            "Scan finished: 5 plug-ins in 1 file, 2 skipped"
        );
        p.phase = ScanPhase::Cancelled;
        assert_eq!(
            p.status_line(),
            "Scan cancelled: 5 plug-ins in 1 file, 2 skipped"
        );
        p.phase = ScanPhase::Failed;
        assert!(p.is_done());
        assert!(p.status_line().starts_with("Scan stopped unexpectedly"));
    }

    #[test]
    fn retry_results_replace_the_first_ones_in_the_counts() {
        let outcome = |status, types: usize| ScanOutcome {
            status,
            types: vec![crate::legacy::CatalogueEntry::default(); types],
            blacklist: false,
            detail: String::new(),
            duration: Duration::ZERO,
            exit_code: None,
        };
        let mut p = progress(ScanPhase::Scanning);
        let slow = outcome(ScanStatus::TimedOut, 0);
        count(&mut p, &slow, 1);
        assert_eq!((p.skipped, p.valid_files, p.plugins_found), (1, 0, 0));
        uncount(&mut p, &slow);
        count(&mut p, &outcome(ScanStatus::Valid, 3), 1);
        assert_eq!((p.skipped, p.valid_files, p.plugins_found), (0, 1, 3));
    }

    #[test]
    fn a_dying_scan_thread_does_not_look_like_a_running_scan() {
        let shared = Arc::new(Shared::new(1));
        drop(FailGuard(Arc::clone(&shared)));
        assert_eq!(shared.lock().progress.phase, ScanPhase::Failed);

        // A finished scan stays finished.
        shared.lock().progress.phase = ScanPhase::Finished;
        drop(FailGuard(Arc::clone(&shared)));
        assert_eq!(shared.lock().progress.phase, ScanPhase::Finished);
    }

    #[test]
    fn status_lines_name_the_format_and_count_the_seconds_of_a_slow_file() {
        let mut p = progress(ScanPhase::Scanning);
        p.candidates = 40;
        p.scanned = 2;
        p.plugins_found = 3;
        let begun = Instant::now();
        let mut a = ScanActivity {
            in_flight: vec![InFlight {
                path: PathBuf::from("C:/Plugins/ACE Bridge 2.vst3"),
                format: PluginFormatKind::Vst3,
                started: begun,
                step: WorkerStep::Running,
                step_elapsed: Duration::ZERO,
            }],
            ..ScanActivity::default()
        };
        assert_eq!(
            p.status_line_at(&a, begun + Duration::from_millis(500)),
            "Scanning 3 of 40: ACE Bridge 2 [VST3] (3 found, 0 skipped)"
        );
        assert_eq!(
            p.status_line_at(&a, begun + Duration::from_secs(12)),
            "Still scanning ACE Bridge 2 [VST3]... 12 s (2 of 40 done, 3 found, 0 skipped)"
        );
        a.in_flight[0].step = WorkerStep::WaitingForWorker;
        assert_eq!(
            p.status_line_at(&a, begun + Duration::from_secs(3)),
            "ACE Bridge 2 [VST3]: waiting for a free scan worker... 3 s"
        );
        a.in_flight.clear();
        a.detail = Some("Saving the scan cache".to_owned());
        assert!(
            p.status_line_at(&a, begun)
                .ends_with(": Saving the scan cache")
        );
        p.phase = ScanPhase::Finished;
        assert_eq!(p.status_line_at(&a, begun), p.status_line());
        assert_eq!(ScanProgress::default().folders, 0);
    }

    #[test]
    fn a_missing_worker_is_an_error_up_front() {
        let scanner = IsolatedScanner::new("no/such/hyperion-plugin-scanner");
        let error = ScanJob::start(scanner, ScanPlan::with_folders(Vec::new()), None).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn the_standard_plan_covers_vst3_and_clap_with_one_retry() {
        let plan = ScanPlan::standard(&["D:\\Mine".to_owned()]);
        let mut formats = vec![PluginFormatKind::Vst3, PluginFormatKind::Clap];
        if cfg!(all(target_os = "linux", feature = "lv2-lilv")) {
            formats.push(PluginFormatKind::Lv2);
        }
        assert_eq!(plan.formats, formats);
        assert_eq!(plan.retry_timeout, Some(SLOW_RETRY_TIMEOUT));
        assert_eq!(plan.folders.last(), Some(&PathBuf::from("D:\\Mine")));
        assert!(plan.folders.len() > 1, "default folders come first");
    }
}
