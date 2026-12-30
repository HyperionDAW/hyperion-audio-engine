//! Developer tool: compatibility sweep of the installed VST3 and CLAP plug-ins. Runs third-party
//! code; never part of the test suite.
//!
//! ```text
//! plugin_sweep --out <tsv> [--jobs N] [--scan-timeout SECS] [--child-timeout SECS]
//!              [--from <plugins tsv>] [--list-only] [--limit N] [--exit-after SECS]
//!              [--retry-slow <plugins tsv>] [--live-export]
//! ```
//!
//! 1. Scan: every candidate in the standard folders with the application's isolated scanner
//!    (`scan_worker` next to this binary). A module the scanner flags as sandbox-only (it took
//!    its worker down) is listed again inside the sandbox, as the application does. The list of
//!    plug-ins goes to `<out>.plugins.tsv`; `--from` reuses such a list and skips the scan.
//!    `--retry-slow` scans only the files such a list timed out on, with the application's
//!    slow-retry watchdog.
//! 2. Sweep: one child process of this binary per plug-in (a crash ends only that child), in
//!    process by default, sandboxed for sandbox-only modules (as the application decides it).
//!    The child instantiates, prepares (48 kHz, 512, realtime), processes silent blocks and a
//!    note, reads the latency, opens and closes the editor in a window shown without
//!    activation, saves the state and loads it back, releases and drops the plug-in. Each step
//!    is announced on its standard output, so a crash or a hang names the step.
//!
//! `--live-export` replaces step 2: each child plays the plug-in live through the engine and
//! exports it with the same instance, as the application's export does, and the row compares
//! the two (see `live_export`).
//!
//! Two side modes, both read-only on the preset files:
//! `plugin_sweep --preset-check <module.vst3> <preset> [<other preset>]` loads the module's class
//! the preset was written for in process and applies the preset with the slot call
//! (`presets::apply_vst3_preset_and_save`); a preset of another class must be refused.
//! `plugin_sweep --validate-presets <folder>...` reads and validates every `.vstpreset` /
//! `.vst3preset` under the folders and prints counts.
//!
//! Timing: `HYP_SWEEP_STEP_TIMES` gives each child step a `took` line (milliseconds),
//! `HYP_SWEEP_EDITOR_REOPEN` opens the editor a second time and `HYP_SWEEP_REOPEN` creates,
//! prepares, releases and drops the plug-in once more after the first drop.
//!
//! A plug-in that opens a top-level window of its own (licence, activation, vendor dialog) is
//! left alone: the child stops at once and the row says "needs user". Nothing is written next
//! to the plug-ins and no preset file is touched; plug-ins may still write their own settings.
//! The console shows counts only; names and paths go to the `--out` file (outside the
//! repository).
#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::too_many_lines,
    reason = "developer tool: console report and small counts"
)]

#[path = "common/popups.rs"]
mod popups_common;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use hyperion_core::{
    AudioBuffer, Event, EventBody, EventBuffer, PrepareInfo, ProcessContext, ProcessMode,
    ProcessStatus, TransportInfo,
};
use hyperion_plugin_host::hosting::{self, Hosting, SandboxSetup, legacy_open_id};
use hyperion_plugin_host::legacy::CatalogueEntry;
// The sandbox worker is Windows-only; elsewhere every plug-in runs in process.
#[cfg(windows)]
use hyperion_plugin_host::sandbox::{SANDBOX_FLAG, run_sandbox};
use hyperion_plugin_host::scan::{IsolatedScanner, ScanStatus, find_candidates, is_hostable_path};
use hyperion_plugin_host::{
    ClapFormat, InstantiateConfig, ParentWindow, PluginCategory, PluginDescriptor, PluginFormat,
    PluginFormatKind, PluginInstance, Vst3Format,
};
use popups_common::popups;

const RATE: f64 = 48_000.0;
const BLOCK: u32 = 512;

fn main() -> ExitCode {
    #[cfg(windows)]
    if std::env::args_os().skip(1).any(|a| a == SANDBOX_FLAG) {
        return ExitCode::from(u8::try_from(run_sandbox()).unwrap_or(1));
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--one") => child(&args[1..]),
        Some("--preset-check") => return preset_check(&args[1..]),
        Some("--validate-presets") => return validate_presets(&args[1..]),
        Some("--classes") => return classes(&args[1..]),
        Some("--marker-verdict") => return marker_verdict(&args[1..]),
        _ => {}
    }
    match parse_options(&args) {
        Ok(options) => {
            driver(&options);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(2)
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Driver

struct Options {
    out: PathBuf,
    jobs: usize,
    scan_timeout: Duration,
    child_timeout: Duration,
    from: Option<PathBuf>,
    list_only: bool,
    retry_slow: Option<PathBuf>,
    limit: usize,
    exit_after: Option<Duration>,
    /// The children compare live playback with the export instead of the compatibility steps.
    live_export: bool,
}

fn parse_options(args: &[String]) -> Result<Options, String> {
    let mut options = Options {
        out: PathBuf::new(),
        jobs: 2,
        scan_timeout: Duration::from_secs(45),
        child_timeout: Duration::from_secs(180),
        from: None,
        list_only: false,
        retry_slow: None,
        limit: usize::MAX,
        exit_after: None,
        live_export: false,
    };
    let mut out = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{arg} needs a value"));
        let secs = |v: String| {
            v.parse::<u64>()
                .map(Duration::from_secs)
                .map_err(|e| e.to_string())
        };
        match arg.as_str() {
            "--out" => out = Some(PathBuf::from(value()?)),
            "--jobs" => options.jobs = value()?.parse().map_err(|e| format!("--jobs: {e}"))?,
            "--scan-timeout" => options.scan_timeout = secs(value()?)?,
            "--child-timeout" => options.child_timeout = secs(value()?)?,
            "--from" => options.from = Some(PathBuf::from(value()?)),
            "--list-only" => options.list_only = true,
            "--retry-slow" => options.retry_slow = Some(PathBuf::from(value()?)),
            "--limit" => options.limit = value()?.parse().map_err(|e| format!("--limit: {e}"))?,
            "--exit-after" => options.exit_after = Some(secs(value()?)?),
            "--live-export" => options.live_export = true,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    options.out = out.ok_or("--out <file> is required")?;
    options.jobs = options.jobs.clamp(1, 4);
    Ok(options)
}

/// One plug-in to sweep: format, hosting and the catalogue entry that names it.
#[derive(Clone)]
struct Planned {
    kind: PluginFormatKind,
    hosting: Hosting,
    entry: CatalogueEntry,
}

fn kind_text(kind: PluginFormatKind) -> &'static str {
    match kind {
        PluginFormatKind::Clap => "CLAP",
        _ => "VST3",
    }
}

fn parse_kind(text: &str) -> Option<PluginFormatKind> {
    match text {
        "VST3" => Some(PluginFormatKind::Vst3),
        "CLAP" => Some(PluginFormatKind::Clap),
        _ => None,
    }
}

impl Planned {
    fn line(&self) -> String {
        format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            kind_text(self.kind),
            self.hosting.as_str(),
            self.entry.class_uid,
            self.entry.older_uid,
            self.entry.location,
            self.entry.name,
            self.entry.vendor,
            self.entry.version,
        )
    }

    fn parse(line: &str) -> Option<Self> {
        let cols: Vec<&str> = line.split('\t').collect();
        let entry = CatalogueEntry {
            class_uid: cols.get(2)?.parse().ok()?,
            older_uid: cols.get(3)?.parse().ok()?,
            location: (*cols.get(4)?).to_owned(),
            name: (*cols.get(5)?).to_owned(),
            vendor: cols.get(6).copied().unwrap_or_default().to_owned(),
            version: cols.get(7).copied().unwrap_or_default().to_owned(),
            ..CatalogueEntry::default()
        };
        Some(Self {
            kind: parse_kind(cols.first()?)?,
            hosting: Hosting::parse(cols.get(1)?)?,
            entry,
        })
    }
}

/// Candidates of `format` under `root`: hostable files and bundles (bundles are not entered).
fn candidates(root: &Path, format: PluginFormatKind, out: &mut Vec<PathBuf>) {
    out.extend(
        find_candidates(&[root.to_path_buf()], format)
            .into_iter()
            .filter(|path| is_hostable_path(path, format)),
    );
}

fn sibling_exe(name: &str) -> PathBuf {
    let path = std::env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.parent()
                .map(|d| d.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)))
        })
        .filter(|p| p.is_file());
    path.unwrap_or_else(|| {
        eprintln!("{name} not built next to this binary");
        std::process::exit(2);
    })
}

/// Scans every candidate; returns the plug-ins and the scan summary lines.
fn scan(options: &Options) -> (Vec<Planned>, String) {
    let mut work: Vec<(PluginFormatKind, PathBuf)> = Vec::new();
    for kind in [PluginFormatKind::Vst3, PluginFormatKind::Clap] {
        let format: Box<dyn PluginFormat> = match kind {
            PluginFormatKind::Clap => Box::new(ClapFormat::new()),
            _ => Box::new(Vst3Format::new()),
        };
        let mut found = Vec::new();
        for root in format.default_search_paths() {
            candidates(&root, kind, &mut found);
        }
        found.sort();
        found.dedup();
        work.extend(found.into_iter().map(|p| (kind, p)));
    }
    let mut scanner = IsolatedScanner::new(sibling_exe("scan_worker"))
        .with_timeouts(options.scan_timeout, options.scan_timeout * 4);
    if let Some(list) = &options.retry_slow {
        // The files an earlier scan timed out on, once more with the application's slow-retry
        // watchdog.
        let text = std::fs::read_to_string(list).unwrap_or_default();
        work = text
            .lines()
            .filter_map(|line| {
                let cols: Vec<&str> = line.split('\t').collect();
                (cols.first() == Some(&"# scan")
                    && cols.get(2) == Some(&ScanStatus::TimedOut.label()))
                .then(|| Some((parse_kind(cols.get(1)?)?, PathBuf::from(cols.get(4)?))))
                .flatten()
            })
            .collect();
        scanner = scanner.for_slow_retry();
    }
    println!("candidates: {}", work.len());
    let queue = Mutex::new(work);
    let found: Mutex<Vec<Planned>> = Mutex::default();
    let report: Mutex<String> = Mutex::default();
    let counts: Mutex<BTreeMap<String, usize>> = Mutex::default();
    let cancel = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 0..options.jobs {
            scope.spawn(|| {
                while let Some((kind, path)) = queue.lock().ok().and_then(|mut q| q.pop()) {
                    let mut outcome = scanner.scan_file(&path, kind, &cancel);
                    let mut hosting = Hosting::InProcess;
                    if outcome.is_sandbox_only() {
                        outcome = scanner.for_sandbox_rescan().scan_file(&path, kind, &cancel);
                        hosting = Hosting::Sandboxed;
                    }
                    if let Ok(mut c) = counts.lock() {
                        *c.entry(format!(
                            "{} {}{}",
                            kind_text(kind),
                            outcome.status.label(),
                            if hosting == Hosting::Sandboxed {
                                " (sandbox)"
                            } else {
                                ""
                            }
                        ))
                        .or_default() += 1;
                    }
                    if let Ok(mut r) = report.lock() {
                        let _ = writeln!(
                            r,
                            "# scan\t{}\t{}\t{:.1}s\t{}\t{}",
                            kind_text(kind),
                            outcome.status.label(),
                            outcome.duration.as_secs_f64(),
                            path.display(),
                            outcome.detail.replace(['\t', '\n'], " ")
                        );
                    }
                    if outcome.status != ScanStatus::Valid {
                        continue;
                    }
                    if let Ok(mut f) = found.lock() {
                        f.extend(outcome.types.into_iter().map(|entry| Planned {
                            kind,
                            hosting,
                            entry,
                        }));
                    }
                }
            });
        }
    });
    for (label, n) in counts.into_inner().unwrap_or_default() {
        println!("  {label}: {n}");
    }
    let mut found = found.into_inner().unwrap_or_default();
    found.sort_by(|a, b| {
        (&a.entry.location, &a.entry.name).cmp(&(&b.entry.location, &b.entry.name))
    });
    (found, report.into_inner().unwrap_or_default())
}

fn plugins_file(out: &Path) -> PathBuf {
    let mut name = out.as_os_str().to_owned();
    name.push(".plugins.tsv");
    PathBuf::from(name)
}

fn driver(options: &Options) {
    let started = Instant::now();
    if let Some(limit) = options.exit_after {
        std::thread::spawn(move || {
            std::thread::sleep(limit);
            eprintln!("--exit-after reached");
            std::process::exit(3);
        });
    }
    let plugins: Vec<Planned> = if let Some(from) = &options.from {
        let text = std::fs::read_to_string(from).unwrap_or_else(|e| {
            eprintln!("{}: {e}", from.display());
            std::process::exit(2);
        });
        text.lines().filter_map(Planned::parse).collect()
    } else {
        let (plugins, report) = scan(options);
        let mut text = report;
        for p in &plugins {
            text.push_str(&p.line());
            text.push('\n');
        }
        if let Err(e) = std::fs::write(plugins_file(&options.out), text) {
            eprintln!("plugins list: {e}");
        }
        plugins
    };
    let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
    for p in &plugins {
        *by_kind
            .entry(format!("{} {}", kind_text(p.kind), p.hosting.as_str()))
            .or_default() += 1;
    }
    println!(
        "plug-ins: {} ({:.0} s)",
        plugins.len(),
        started.elapsed().as_secs_f64()
    );
    for (k, n) in &by_kind {
        println!("  {k}: {n}");
    }
    if options.list_only {
        return;
    }

    let exe = std::env::current_exe().unwrap_or_default();
    let queue: Mutex<Vec<(usize, Planned)>> = Mutex::new(
        plugins
            .into_iter()
            .take(options.limit)
            .enumerate()
            .rev()
            .collect(),
    );
    let total = queue.lock().map(|q| q.len()).unwrap_or(0);
    let rows: Mutex<Vec<(usize, String)>> = Mutex::default();
    let verdicts: Mutex<BTreeMap<String, usize>> = Mutex::default();
    let write = |rows: &[(usize, String)]| {
        let mut sorted = rows.to_vec();
        sorted.sort_by_key(|r| r.0);
        let mut text = String::from(
            "name\tvendor\tformat\tversion\thosting\tresult\tstep\tlatency\tseconds\tdetail\tpath\n",
        );
        for (_, row) in sorted {
            text.push_str(&row);
            text.push('\n');
        }
        if let Err(e) = std::fs::write(&options.out, text) {
            eprintln!("out: {e}");
        }
    };
    std::thread::scope(|scope| {
        for _ in 0..options.jobs {
            scope.spawn(|| {
                while let Some((index, plugin)) = queue.lock().ok().and_then(|mut q| q.pop()) {
                    let (row, verdict) =
                        run_child(&exe, &plugin, options.child_timeout, options.live_export);
                    let done = if let Ok(mut r) = rows.lock() {
                        r.push((index, row));
                        write(&r);
                        r.len()
                    } else {
                        0
                    };
                    if let Ok(mut v) = verdicts.lock() {
                        *v.entry(verdict).or_default() += 1;
                    }
                    if done % 25 == 0 || done == total {
                        println!(
                            "swept {done}/{total} ({:.0} s)",
                            started.elapsed().as_secs_f64()
                        );
                    }
                }
            });
        }
    });
    println!("results:");
    for (verdict, n) in verdicts.into_inner().unwrap_or_default() {
        println!("  {verdict}: {n}");
    }
}

/// Ties a child of the sweep to the sweep's life, as the application does with its scan
/// workers: every child goes into one job object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`,
/// whose only handle this process keeps, so the system ends the children when the sweep ends
/// in any way (done, killed at a tool timeout, crashed). Processes a plug-in starts from a
/// child may break away (licence helpers). Best effort: a refusal leaves the child unbound.
#[cfg(windows)]
fn bind_child(child: &std::process::Child) {
    use std::os::windows::io::AsRawHandle as _;
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };

    /// The job handle, kept open until the process ends on purpose.
    static JOB: OnceLock<usize> = OnceLock::new();
    let job = *JOB.get_or_init(|| {
        // SAFETY: plain Win32 calls with valid arguments; `info` is a zeroed plain C struct
        // that outlives the call.
        unsafe {
            let job = CreateJobObjectW(core::ptr::null(), core::ptr::null());
            if job.is_null() {
                return 0;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = core::mem::zeroed();
            info.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()).unwrap_or(0),
            );
            job as usize
        }
    });
    if job != 0 {
        // SAFETY: `job` is the live job handle above (never closed) and the child's handle is
        // valid while `child` is borrowed.
        unsafe { AssignProcessToJobObject(job as HANDLE, child.as_raw_handle() as HANDLE) };
    }
}

#[cfg(not(windows))]
fn bind_child(_child: &std::process::Child) {}

/// Runs one child; returns the result row and its verdict for the summary.
fn run_child(
    exe: &Path,
    plugin: &Planned,
    timeout: Duration,
    live_export: bool,
) -> (String, String) {
    let started = Instant::now();
    // The child reports into its own file, not its standard output: some plug-ins take over
    // the C runtime's standard output, and the report lines were lost on a pipe.
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir();
    let report = dir.join(format!("hyp-sweep-{}-{n}.txt", std::process::id()));
    let noise = dir.join(format!("hyp-sweep-{}-{n}.out", std::process::id()));
    let _ = std::fs::remove_file(&report);
    let stdout = std::fs::File::create(&noise).map_or_else(|_| Stdio::null(), Stdio::from);
    let mut command = Command::new(exe);
    if live_export {
        command.env(LIVE_EXPORT_ENV, "1");
    }
    let spawned = command
        .arg("--one")
        .arg(kind_text(plugin.kind))
        .arg(plugin.hosting.as_str())
        .arg(plugin.entry.class_uid.to_string())
        .arg(plugin.entry.older_uid.to_string())
        .arg(&plugin.entry.location)
        .arg(&plugin.entry.name)
        .env(REPORT_ENV, &report)
        .stdout(stdout)
        .stderr(Stdio::inherit())
        .stdin(Stdio::null())
        // Some plug-ins write files into the current directory (an empty `log.mll` was seen).
        .current_dir(std::env::temp_dir())
        .spawn();
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            return (
                row(plugin, "failed", "start", "", 0.0, &e.to_string()),
                "failed".into(),
            );
        }
    };
    bind_child(&child);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() > timeout => {
                let _ = child.kill();
                // A killed child can stay stuck in the kernel for good (a driver that never
                // completes its I/O): it reports exited but is never signalled, and an
                // unbounded `wait` hung the whole sweep on it. Wait a while, then move on.
                let killed = Instant::now();
                while killed.elapsed() < Duration::from_secs(10)
                    && matches!(child.try_wait(), Ok(None))
                {
                    std::thread::sleep(Duration::from_millis(50));
                }
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => break None,
        }
    };
    let lines: Vec<String> = std::fs::read_to_string(&report)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    let _ = std::fs::remove_file(&report);
    let _ = std::fs::remove_file(&noise);
    let field = |key: &str| {
        lines
            .iter()
            .rev()
            .find_map(|l| l.strip_prefix(key).map(str::to_owned))
    };
    let step = field("step\t").unwrap_or_else(|| "start".to_owned());
    let latency = field("latency\t").unwrap_or_default();
    let secs = started.elapsed().as_secs_f64();
    let mut shown = plugin.clone();
    if let Some(info) = field("info\t") {
        let mut parts = info.split('\t');
        shown.entry.name = parts.next().unwrap_or_default().to_owned();
        shown.entry.vendor = parts.next().unwrap_or_default().to_owned();
        shown.entry.version = parts.next().unwrap_or_default().to_owned();
    }
    if let Some(result) = field("result\t") {
        let mut parts = result.splitn(3, '\t');
        let verdict = parts.next().unwrap_or_default().to_owned();
        let at = parts.next().unwrap_or_default();
        let mut detail = parts.next().unwrap_or_default().to_owned();
        if let Some(peak) = field("peak	") {
            let _ = write!(detail, ", peak {peak}");
        }
        return (row(&shown, &verdict, at, &latency, secs, &detail), verdict);
    }
    match status {
        None => (
            row(
                &shown,
                "hang",
                &step,
                &latency,
                secs,
                &field("stack\t").map_or_else(
                    || "killed at the child timeout".to_owned(),
                    |s| format!("killed at the child timeout; waiting in {s}"),
                ),
            ),
            "hang".into(),
        ),
        Some(status) => {
            let code = status.code().unwrap_or(-1);
            (
                row(
                    &shown,
                    "crash",
                    &step,
                    &latency,
                    secs,
                    &format!("process ended 0x{:08X}", code as u32),
                ),
                "crash".into(),
            )
        }
    }
}

fn row(
    plugin: &Planned,
    verdict: &str,
    step: &str,
    latency: &str,
    secs: f64,
    detail: &str,
) -> String {
    let clean = |s: &str| s.replace(['\t', '\n', '\r'], " ");
    format!(
        "{}\t{}\t{}\t{}\t{}\t{verdict}\t{step}\t{latency}\t{secs:.1}\t{}\t{}",
        clean(&plugin.entry.name),
        clean(&plugin.entry.vendor),
        kind_text(plugin.kind),
        clean(&plugin.entry.version),
        plugin.hosting.as_str(),
        clean(detail),
        clean(&plugin.entry.location),
    )
}

// ---------------------------------------------------------------------------------------------
// Child: one plug-in, every step announced on standard output.

/// Environment variable naming the child's report file.
const REPORT_ENV: &str = "HYP_SWEEP_REPORT";

/// Appends one report line (the report file of [`REPORT_ENV`], else standard output).
fn say(line: &str) {
    if let Some(step) = line.strip_prefix("step\t") {
        watch_step(step);
    }
    if let Some(path) = std::env::var_os(REPORT_ENV)
        && let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        let _ = writeln!(file, "{line}");
        let _ = file.flush();
        return;
    }
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn finish(verdict: &str, step: &str, detail: &str) -> ! {
    // Closes the last step's `took` line.
    watch_step("end");
    // A fault the shield contained on this thread names its module and address.
    let site = hyperion_plugin_host::shield::last_fault_site()
        .map(|s| format!(" ({s})"))
        .unwrap_or_default();
    say(&format!("result\t{verdict}\t{step}\t{detail}{site}"));
    std::process::exit(0);
}

/// The child's main thread (for the last-chance fault line).
static MAIN_THREAD: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// A fault no shield contained, about to end the child: one `fault` line naming the thread and,
/// on Windows x64, the site.
extern "C" fn unhandled_fault(code: u32) {
    let me = hyperion_plugin_host::shield::current_thread_id();
    let thread = if me == MAIN_THREAD.load(std::sync::atomic::Ordering::Relaxed) {
        "main thread".to_owned()
    } else {
        format!("thread {me}")
    };
    let site = hyperion_plugin_host::shield::last_fault_site().unwrap_or_default();
    say(&format!("fault\t0x{code:08X} on {thread} {site}"));
}

fn child(args: &[String]) -> ! {
    MAIN_THREAD.store(
        hyperion_plugin_host::shield::current_thread_id(),
        std::sync::atomic::Ordering::Relaxed,
    );
    hyperion_plugin_host::shield::report_unhandled_faults(unhandled_fault);
    // As the application's main thread (drag and drop) and the sandbox worker: plug-in editors
    // use COM without initialising it.
    hyperion_plugin_host::scan::init_com();
    // `HYP_SWEEP_MARKER_DIR` set: the crash marker is on, as in the application, so a hang or a
    // crash the parent ends leaves the plug-in on it (`--marker-verdict` reads it back).
    if let Some(dir) = std::env::var_os("HYP_SWEEP_MARKER_DIR") {
        hyperion_plugin_host::crash_marker::set_folder(Some(PathBuf::from(dir)));
    }
    let (Some(kind), Some(hosting), Some(uid), Some(duid), Some(path), Some(name)) = (
        args.first().and_then(|k| parse_kind(k)),
        args.get(1).and_then(|h| Hosting::parse(h)),
        args.get(2).and_then(|v| v.parse().ok()),
        args.get(3).and_then(|v| v.parse().ok()),
        args.get(4),
        args.get(5),
    ) else {
        finish("failed", "start", "bad child arguments");
    };
    let entry = CatalogueEntry {
        name: name.clone(),
        class_uid: uid,
        older_uid: duid,
        location: path.clone(),
        ..CatalogueEntry::default()
    };
    let config = InstantiateConfig::new(RATE, BLOCK);
    let before = popups::visible_windows();
    let check_popups = |step: &str| {
        let new = popups::describe_new(&before);
        if !new.is_empty() {
            // Left alone: the process ends with the dialog still open.
            finish(
                "needs user",
                step,
                &format!("the plug-in opened a window of its own: {}", new.join("; ")),
            );
        }
    };

    say("step\tinstantiate");
    let make = || match hosting {
        Hosting::InProcess => match kind {
            PluginFormatKind::Clap => {
                let format = ClapFormat::new();
                format
                    .unopened_descriptor_for_legacy(&entry)
                    .and_then(|d| format.instantiate(&d, &config))
            }
            _ => Vst3Format::new().instantiate_legacy(&entry, &config),
        },
        Hosting::Sandboxed => {
            let descriptor = PluginDescriptor {
                format: kind,
                id: legacy_open_id(&entry),
                name: entry.name.clone(),
                vendor: String::new(),
                version: String::new(),
                category: PluginCategory::Other,
                sub_categories: Vec::new(),
                path: PathBuf::from(path),
                layout: hyperion_core::BusLayout::default(),
                has_editor: true,
                sdk_version: String::new(),
            };
            let setup = SandboxSetup {
                worker: std::env::current_exe().ok(),
                slow_creations_file: None,
            };
            hosting::instantiate(&descriptor, &config, Hosting::Sandboxed, &setup)
        }
    };
    let mut instance = make().unwrap_or_else(|e| finish("failed", "instantiate", &e.to_string()));
    let descriptor = instance.controller.descriptor().clone();
    say(&format!(
        "info\t{}\t{}\t{}",
        descriptor.name, descriptor.vendor, descriptor.version
    ));
    check_popups("instantiate");
    crashed(&instance, "instantiate");
    if std::env::var_os(LIVE_EXPORT_ENV).is_some() {
        live_export::run(instance, &check_popups);
    }
    // `HYP_SWEEP_PARAMS` set: every parameter with its value and the plug-in's text for it.
    if std::env::var_os("HYP_SWEEP_PARAMS").is_some() {
        let c = &instance.controller;
        for p in c.params() {
            let value = c.param_value(p.id);
            say(&format!(
                "param\t{}\t{value:.4}\t{}",
                p.name,
                c.format_param(p.id, value)
            ));
        }
    }

    // `HYP_SWEEP_EDITOR_FIRST` (any value): opens the editor right after creation, before
    // prepare and the first block, as the application does when a plug-in was just picked, and says
    // whether a visible window of the plug-in was in the container when the
    // open returned and again after 400 ms of messages and idle calls.
    let mut first_note = String::new();
    if std::env::var_os("HYP_SWEEP_EDITOR_FIRST").is_some() && instance.controller.has_editor() {
        say("step\teditor first");
        let opened = popups::with_host_window(|parent| {
            let editor = instance.controller.open_editor_scaled(parent, 1.0)?;
            let at_open = instance
                .controller
                .last_editor_open()
                .and_then(|r| r.visible_child);
            let until = Instant::now() + Duration::from_millis(400);
            while Instant::now() < until {
                instance.controller.idle();
                popups::pump_for(Duration::from_millis(20));
            }
            let later = child_visible(parent);
            drop(editor);
            Ok((at_open, later))
        });
        match opened {
            Ok((at_open, later)) => {
                first_note = format!("visible at open {at_open:?}, after 400 ms {later:?}");
                say(&format!("editor first\t{first_note}"));
            }
            Err(e) => finish("failed", "editor first", &e.to_string()),
        }
        crashed(&instance, "editor first");
        check_popups("editor first");
        for _ in 0..25 {
            instance.controller.idle();
            popups::pump_for(Duration::from_millis(20));
        }
    }

    say("step\tprepare");
    let layout = descriptor.layout.clone();
    if let Err(e) = instance.processor.prepare(&PrepareInfo {
        sample_rate: RATE,
        max_block_frames: BLOCK,
        mode: ProcessMode::Realtime,
        layout: layout.clone(),
    }) {
        finish("failed", "prepare", &e.to_string());
    }
    say(&format!("latency\t{}", instance.processor.latency_frames()));
    say(&format!(
        "tail\tafter prepare\t{:?}",
        instance.processor.tail()
    ));
    check_popups("prepare");

    say("step\tprocess");
    if let Err(e) = process(&mut instance) {
        // A faulted instance names its fault in the error of the next controller call.
        let fault = instance
            .controller
            .save_state()
            .err()
            .map(|f| format!(" ({f})"))
            .unwrap_or_default();
        finish(
            "failed",
            "process",
            &format!("{e}{fault}, layout {:?}", descriptor.layout),
        );
    }
    crashed(&instance, "process");
    instance.controller.idle();
    say(&format!("latency\t{}", instance.processor.latency_frames()));
    say(&format!(
        "tail\tafter blocks\t{:?}",
        instance.processor.tail()
    ));
    check_popups("process");
    tail_params(&mut instance);

    let mut editor_note = "no editor".to_owned();
    // `HYP_SWEEP_NO_EDITOR` (any value) skips the editor step, to tell its effects apart.
    // `HYP_SWEEP_EDITOR_REOPEN` set: the editor is opened a second time after it closed.
    let rounds = if std::env::var_os("HYP_SWEEP_EDITOR_REOPEN").is_some() {
        2
    } else {
        1
    };
    for round in 0..rounds {
        if !instance.controller.has_editor() || std::env::var_os("HYP_SWEEP_NO_EDITOR").is_some() {
            break;
        }
        say(if round == 0 {
            "step\teditor"
        } else {
            "step\teditor reopen"
        });
        let opened = popups::with_host_window(|parent| {
            let editor = instance.controller.open_editor_scaled(parent, 1.0)?;
            let size = editor.native_size();
            // The open call alone is the `editor` step's time; the shown pump is its own.
            say("step\teditor shown");
            let until = Instant::now() + Duration::from_millis(400);
            while Instant::now() < until {
                instance.controller.idle();
                popups::pump_for(Duration::from_millis(20));
            }
            // `HYP_SWEEP_SHOT=<file.png>`: a picture of the open editor (does it show a notice?).
            #[cfg(windows)]
            if let (Some(shot), ParentWindow::Win32 { hwnd }) =
                (std::env::var_os("HYP_SWEEP_SHOT"), parent)
            {
                let saved = popups_common::save_window_png(hwnd, Path::new(&shot));
                say(&format!("shot\t{saved:?}"));
            }
            say("step\teditor close");
            drop(editor);
            Ok(size)
        });
        say("step\teditor closed");
        match opened {
            Ok((w, h)) => editor_note = format!("editor {w}x{h}"),
            Err(e) => finish("failed", "editor", &e.to_string()),
        }
        crashed(&instance, "editor");
        check_popups("editor");
        // The application keeps pumping messages and calling `idle` after an editor closes:
        // plug-ins that tear their editor down from a posted message or timer finish that
        // before the next call.
        for _ in 0..25 {
            instance.controller.idle();
            popups::pump_for(Duration::from_millis(20));
        }
    }

    if !first_note.is_empty() {
        editor_note = format!("{editor_note}, first open {first_note}");
    }

    say("step\tstate save");
    let state = instance
        .controller
        .save_state()
        .unwrap_or_else(|e| finish("failed", "state save", &e.to_string()));
    say("step\tstate restore");
    if let Err(e) = instance.controller.load_state(&state) {
        finish("failed", "state restore", &e.to_string());
    }
    crashed(&instance, "state");
    check_popups("state");

    say("step\trelease");
    instance.processor.release();
    crashed(&instance, "release");
    say("step\tdrop");
    drop(instance);
    check_popups("drop");
    // `HYP_SWEEP_REOPEN` set: the plug-in is created, prepared, released and dropped once more,
    // as a project reopen does with a module already loaded.
    if std::env::var_os("HYP_SWEEP_REOPEN").is_some() {
        say("step\treinstantiate");
        let mut again =
            make().unwrap_or_else(|e| finish("failed", "reinstantiate", &e.to_string()));
        check_popups("reinstantiate");
        say("step\treprepare");
        if let Err(e) = again.processor.prepare(&PrepareInfo {
            sample_rate: RATE,
            max_block_frames: BLOCK,
            mode: ProcessMode::Realtime,
            layout: layout.clone(),
        }) {
            finish("failed", "reprepare", &e.to_string());
        }
        say("step\trerelease");
        again.processor.release();
        crashed(&again, "rerelease");
        say("step\tredrop");
        drop(again);
        check_popups("redrop");
    }
    // As at application shutdown: the modules kept for the session run their exit functions.
    // `HYP_SWEEP_EXIT_DELAY_MS`: time the plug-in's own threads get before that (default 0).
    if let Some(ms) = std::env::var("HYP_SWEEP_EXIT_DELAY_MS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        popups::pump_for(Duration::from_millis(ms));
    }
    // `HYP_SWEEP_SKIP_MODULE_EXIT` set: the modules stay loaded until the process ends, as in an
    // application that ends without releasing them (exit-crash checks).
    if std::env::var_os("HYP_SWEEP_SKIP_MODULE_EXIT").is_none() {
        say("step\tmodule exit");
        hyperion_plugin_host::vst3::module::release_session_modules();
    }
    finish(
        "ok",
        "",
        &format!("{editor_note}, state {} bytes", state.data.len()),
    );
}

/// Whether a direct child window of `parent` is visible (the plug-in's editor in the host
/// window); `None` off Windows.
#[cfg(windows)]
fn child_visible(parent: ParentWindow) -> Option<bool> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GW_CHILD, GW_HWNDNEXT, GetWindow, IsWindowVisible,
    };
    let ParentWindow::Win32 { hwnd } = parent else {
        return None;
    };
    // SAFETY: plain queries on the host window this tool created and its children.
    unsafe {
        let mut child = GetWindow(hwnd as _, GW_CHILD);
        while !child.is_null() {
            if IsWindowVisible(child) != 0 {
                return Some(true);
            }
            child = GetWindow(child, GW_HWNDNEXT);
        }
    }
    Some(false)
}

/// Whether the editor's view is a visible subview of `parent` (macOS).
#[cfg(target_os = "macos")]
fn child_visible(parent: ParentWindow) -> Option<bool> {
    popups::child_visible(parent)
}

/// Whether a direct child window of `parent` is visible; `None` off Windows and macOS.
#[cfg(not(any(windows, target_os = "macos")))]
fn child_visible(_parent: ParentWindow) -> Option<bool> {
    None
}

fn crashed(instance: &PluginInstance, step: &str) {
    if instance.controller.is_crashed() {
        // Contained by the shield (in process) or the sandbox died: the instance is not called
        // again, and dropping it here could call into it, so the process just ends.
        finish("crash", step, "contained (instance disabled)");
    }
}

/// `HYP_SWEEP_TAIL_PARAMS="<name part>=<normalized>;..."`: sets each parameter whose name contains
/// the part (case-insensitive), runs the blocks again and reports the tail the host's idle rule
/// would read (`Processor::tail`), after those blocks and after a new prepare (does a delay
/// report a longer tail with a longer time or more feedback?).
fn tail_params(instance: &mut PluginInstance) {
    let Ok(spec) = std::env::var("HYP_SWEEP_TAIL_PARAMS") else {
        return;
    };
    for pair in spec.split(';').filter(|p| !p.trim().is_empty()) {
        let Some((part, value)) = pair.split_once('=') else {
            continue;
        };
        let Ok(value) = value.trim().parse::<f64>() else {
            continue;
        };
        let part = part.trim().to_lowercase();
        let found: Vec<_> = instance
            .controller
            .params()
            .iter()
            .filter(|p| p.name.to_lowercase().contains(&part))
            .map(|p| (p.id, p.name.clone()))
            .collect();
        for (id, name) in found {
            let set = instance.controller.set_param_value(id, value);
            let text = instance
                .controller
                .format_param(id, instance.controller.param_value(id));
            say(&format!("tail param\t{name}\t{value}\t{text}\t{set:?}"));
        }
    }
    say("step\ttail params");
    if let Err(e) = process(instance) {
        finish("failed", "tail params", &e);
    }
    instance.controller.idle();
    say(&format!(
        "tail\tafter params and blocks\t{:?}",
        instance.processor.tail()
    ));
    let layout = instance.controller.descriptor().layout.clone();
    if let Err(e) = instance.processor.prepare(&PrepareInfo {
        sample_rate: RATE,
        max_block_frames: BLOCK,
        mode: ProcessMode::Realtime,
        layout,
    }) {
        finish("failed", "tail params prepare", &e.to_string());
    }
    say(&format!(
        "tail\tafter params and prepare\t{:?}",
        instance.processor.tail()
    ));
}

/// 8 silent blocks, a note (C4) held for 24 blocks, 8 blocks after its release; checks the
/// output stays finite and the plug-in reports no error.
fn process(instance: &mut PluginInstance) -> Result<(), String> {
    let layout = instance.controller.descriptor().layout.clone();
    let frames = BLOCK as usize;
    let mut main = AudioBuffer::new(layout.main_channels().max(2), frames);
    let aux_in: Vec<AudioBuffer> = layout
        .aux_inputs()
        .iter()
        .map(|b| AudioBuffer::new(b.channels(), frames))
        .collect();
    let mut aux_out: Vec<AudioBuffer> = layout
        .aux_outputs()
        .iter()
        .map(|b| AudioBuffer::new(b.channels(), frames))
        .collect();
    let mut events_out = EventBuffer::with_capacity(1024);
    let transport = TransportInfo {
        sample_rate: RATE,
        ..TransportInfo::default()
    };
    let on = [Event::new(
        0,
        EventBody::NoteOn {
            channel: 0,
            key: 60,
            velocity: 0.8,
            note_id: 1,
            tuning: 0.0,
        },
    )];
    let off = [Event::new(
        0,
        EventBody::NoteOff {
            channel: 0,
            key: 60,
            velocity: 0.5,
            note_id: 1,
        },
    )];
    // `HYP_SWEEP_TONE` set: a 440 Hz tone at 0.25 on every input channel instead of silence
    // (does an effect pass sound at its defaults?).
    let tone = std::env::var_os("HYP_SWEEP_TONE").is_some();
    let mut statuses: Vec<String> = Vec::new();
    let mut peak = 0.0f32;
    // `HYP_SWEEP_BLOCKS`: how many blocks to run (default 40); `HYP_SWEEP_REALTIME` set: one block
    // per block duration, as a live engine calls it (plug-ins that start up in the background).
    let blocks: usize = std::env::var("HYP_SWEEP_BLOCKS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let realtime = std::env::var_os("HYP_SWEEP_REALTIME").is_some();
    let mut first_sound: Option<usize> = None;
    for block in 0..blocks {
        if realtime {
            std::thread::sleep(Duration::from_secs_f64(f64::from(BLOCK) / RATE));
        }
        for ch in 0..main.num_channels() {
            if tone {
                for (i, s) in main.channel_mut(ch).iter_mut().enumerate() {
                    let n = (block * frames + i) as f32;
                    *s = 0.25 * (n * 440.0 * std::f32::consts::TAU / RATE as f32).sin();
                }
            } else {
                main.channel_mut(ch).fill(0.0);
            }
        }
        events_out.clear();
        let events: &[Event] = match block {
            8 => &on,
            32 => &off,
            _ => &[],
        };
        let aux_views: Vec<_> = aux_in.iter().map(AudioBuffer::view).collect();
        let mut aux_out_views: Vec<_> = aux_out.iter_mut().map(AudioBuffer::view_mut).collect();
        let mut ctx = ProcessContext {
            frames: BLOCK,
            main: main.view_mut(),
            aux_inputs: &aux_views,
            aux_outputs: &mut aux_out_views,
            events_in: events,
            events_out: &mut events_out,
            sysex_in: &[],
            transport: &transport,
        };
        let status = instance.processor.process(&mut ctx);
        if tone {
            statuses.push(format!("{status:?}"));
        }
        if status == ProcessStatus::Error {
            return Err(format!("process status Error at block {block}"));
        }
        for ch in 0..main.num_channels() {
            for &s in main.channel(ch) {
                if !s.is_finite() {
                    return Err(format!("non-finite output at block {block}"));
                }
                peak = peak.max(s.abs());
            }
        }
        if first_sound.is_none() && peak > 0.0 {
            first_sound = Some(block);
        }
        if block % 8 == 7 {
            instance.controller.idle();
        }
    }
    if tone {
        statuses.dedup();
        say(&format!("statuses\t{}", statuses.join(" ")));
        say(&format!("layout\t{layout:?}"));
        say(&format!(
            "start refused\t{}",
            instance.controller.start_refused_count()
        ));
        say(&format!("first sound\t{first_sound:?} of {blocks}"));
    }
    say(&format!("peak\t{peak:.4}"));
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Preset modes

fn preset_check(args: &[String]) -> ExitCode {
    use hyperion_plugin_host::legacy::vst3_preset;
    use hyperion_plugin_host::presets::{self, PresetError};
    let (Some(module), Some(preset)) = (args.first(), args.get(1)) else {
        eprintln!("usage: plugin_sweep --preset-check <module.vst3> <preset> [<other preset>]");
        return ExitCode::from(2);
    };
    let bytes = match vst3_preset::load(Path::new(preset)) {
        Ok(b) => b,
        Err(e) => {
            println!("preset: {e}");
            return ExitCode::from(1);
        }
    };
    let Ok((class, _)) = vst3_preset::to_state(&bytes) else {
        println!("preset: damaged");
        return ExitCode::from(1);
    };
    let format = Vst3Format::new();
    let before_windows = popups::visible_windows();
    let classes = match format.classes(Path::new(module)) {
        Ok((_, c)) => c,
        Err(e) => {
            println!("module: {e}");
            return ExitCode::from(1);
        }
    };
    let Some(info) = classes.iter().find(|c| {
        let cid: [u8; 16] = c.cid.map(|b| b as u8);
        vst3_preset::class_id(&cid) == class
    }) else {
        println!("no class {class} in the module");
        return ExitCode::from(1);
    };
    let id: String = info
        .cid
        .iter()
        .map(|b| format!("{:02X}", *b as u8))
        .collect();
    let mut instance = match format.instantiate_class(
        Path::new(module),
        &id,
        &InstantiateConfig::new(RATE, BLOCK),
    ) {
        Ok(i) => i,
        Err(e) => {
            println!("instantiate: {e}");
            return ExitCode::from(1);
        }
    };
    if !popups::visible_windows().is_subset(&before_windows) {
        println!("needs user: the plug-in opened a window of its own");
        std::process::exit(0);
    }
    let controller = instance.controller.as_mut();
    let before = controller.save_state().map(|s| s.data).unwrap_or_default();
    let started = Instant::now();
    match presets::apply_vst3_preset_and_save(controller, &bytes) {
        Ok(after) => println!(
            "applied: class {class}, {} preset bytes, state {} -> {} bytes, {:.0} ms, state changed: {}",
            bytes.len(),
            before.len(),
            after.data.len(),
            started.elapsed().as_secs_f64() * 1000.0,
            after.data != before
        ),
        Err(e) => println!("apply: {e}"),
    }
    if let Some(other) = args.get(2) {
        match vst3_preset::load(Path::new(other))
            .and_then(|b| presets::apply_vst3_preset_and_save(controller, &b))
        {
            Err(PresetError::WrongVst3Plugin) => {
                println!("other class refused: {}", PresetError::WrongVst3Plugin)
            }
            Err(e) => println!("other preset: {e}"),
            Ok(_) => println!("other preset APPLIED (unexpected)"),
        }
    }
    let crashed = controller.is_crashed();
    println!("crashed: {crashed}");
    if !popups::visible_windows().is_subset(&before_windows) {
        println!("needs user: the plug-in opened a window of its own");
        std::process::exit(0);
    }
    drop(instance);
    ExitCode::SUCCESS
}

fn validate_presets(folders: &[String]) -> ExitCode {
    use hyperion_plugin_host::legacy::vst3_preset;
    /// `depth`: folder levels still to go (a link may lead back up).
    fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        let Some(depth) = depth.checked_sub(1) else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, depth, out);
            } else if vst3_preset::is_preset_file(&path) {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    for folder in folders {
        walk(Path::new(folder), 16, &mut files);
    }
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut chunks: BTreeMap<String, usize> = BTreeMap::new();
    for file in &files {
        let verdict = match vst3_preset::load(file) {
            Ok(bytes) => {
                if let Ok(info) = vst3_preset::validate(&bytes) {
                    for c in &info.chunks {
                        *chunks
                            .entry(String::from_utf8_lossy(&c.id).into_owned())
                            .or_default() += 1;
                    }
                }
                "valid".to_owned()
            }
            Err(e) => {
                eprintln!("{}: {e}", file.display());
                e.to_string()
            }
        };
        *counts.entry(verdict).or_default() += 1;
    }
    println!("preset files: {}", files.len());
    for (verdict, n) in &counts {
        println!("  {verdict}: {n}");
    }
    println!("chunks: {chunks:?}");
    ExitCode::SUCCESS
}

/// `--classes <module.vst3>`: the module's audio classes as `--one` takes them (name, unique id,
/// deprecated id, one per line), from the factory alone (no class is instantiated).
fn classes(args: &[String]) -> ExitCode {
    let Some(path) = args.first() else {
        eprintln!("usage: plugin_sweep --classes <module.vst3>");
        return ExitCode::FAILURE;
    };
    let mut timing = hyperion_plugin_host::scan::ScanTiming::default();
    match Vst3Format::new().catalogue_entries_timed(Path::new(path), true, &mut timing) {
        Ok(list) => {
            for d in list {
                println!("{}\t{}\t{}", d.name, d.class_uid, d.older_uid);
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

/// The step the child's main thread is in and when it began (for the hang watchdog).
static STEP: Mutex<Option<(String, Instant)>> = Mutex::new(None);

/// Seconds a step may run before the watchdog records the main thread's stack
/// (`HYP_SWEEP_STACK_AFTER`, default 60; the child timeout is longer).
fn stack_after() -> Duration {
    std::env::var("HYP_SWEEP_STACK_AFTER")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(Duration::from_secs(60), Duration::from_secs)
}

/// Notes the new step; the first call starts the watchdog thread. A step that runs longer than
/// [`stack_after`] gets one `stack` line: the main thread's frames, innermost first, so a hang
/// names what the plug-in call is waiting on.
/// With `HYP_SWEEP_STEP_TIMES` set, the step that ends gets a `took` line: its name and its
/// milliseconds on the main thread (where a reopen's wait goes, step by step).
fn watch_step(step: &str) {
    static STARTED: std::sync::Once = std::sync::Once::new();
    let ended = STEP
        .lock()
        .ok()
        .and_then(|mut s| s.replace((step.to_owned(), Instant::now())));
    if let Some((name, since)) = ended
        && std::env::var_os("HYP_SWEEP_STEP_TIMES").is_some()
    {
        say(&format!(
            "took\t{name}\t{:.1}",
            since.elapsed().as_secs_f64() * 1000.0
        ));
    }
    STARTED.call_once(|| {
        let tid = hyperion_plugin_host::shield::current_thread_id();
        let limit = stack_after();
        let _ = std::thread::Builder::new()
            .name("sweep-watchdog".into())
            .spawn(move || {
                let mut reported = String::new();
                loop {
                    std::thread::sleep(Duration::from_millis(500));
                    let Some((step, since)) = STEP.lock().ok().and_then(|s| s.clone()) else {
                        continue;
                    };
                    if since.elapsed() < limit || step == reported {
                        continue;
                    }
                    reported.clone_from(&step);
                    let frames = hyperion_plugin_host::shield::thread_stack(tid, 24);
                    say(&format!("stack\t{step}: {}", frames.join(" < ")));
                    dump_threads(&step, tid);
                }
            });
    });
}

/// With `HYP_SWEEP_THREADS_DIR` set, writes every thread's stack (main thread first) to
/// `<dir>/<plug-in>-<step>.txt`, to see what a hung call waits for.
fn dump_threads(step: &str, main: u32) {
    use hyperion_plugin_host::shield;
    let Some(dir) = std::env::var_os("HYP_SWEEP_THREADS_DIR") else {
        return;
    };
    let me = shield::current_thread_id();
    let mut text = String::new();
    let mut tids = shield::process_thread_ids();
    tids.retain(|&t| t != me && t != main);
    tids.insert(0, main);
    for tid in tids {
        let frames = shield::thread_stack(tid, 32);
        let _ = writeln!(
            text,
            "thread {tid}{}",
            if tid == main { " (main)" } else { "" }
        );
        for frame in frames {
            let _ = writeln!(text, "  {frame}");
        }
    }
    // `--one <kind> <hosting> <uid> <duid> <path> <name>`: the plug-in name is the last one.
    // Visible top-level windows of the process (a modal dialog the call may be waiting on).
    let windows = popups::describe_new(&std::collections::HashSet::new());
    let _ = writeln!(text, "windows: {}", windows.join("; "));
    let plugin = std::env::args().next_back().unwrap_or_default();
    let name: String = format!("{plugin}-{step}")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let path = PathBuf::from(dir).join(format!("{name}.txt"));
    let _ = std::fs::write(path, text);
}

/// `--marker-verdict <dir>`: reads the crash marker a child left in `<dir>` (as the application
/// does at start-up), records it as the application would, and prints where each named plug-in
/// runs from now on.
fn marker_verdict(args: &[String]) -> ExitCode {
    let Some(dir) = args.first() else {
        eprintln!("usage: plugin_sweep --marker-verdict <dir>");
        return ExitCode::from(2);
    };
    let left = hyperion_plugin_host::crash_marker::take_previous(Path::new(dir));
    if left.is_empty() {
        println!("marker: empty (the run ended normally)");
        return ExitCode::SUCCESS;
    }
    let mut policy = hyperion_plugin_host::hosting::HostingPolicy::new();
    policy.note_previous_crashes(&left);
    for rule in &left {
        let sandboxed = policy.rules().crashed_before(rule);
        println!(
            "marker: {:?} {} '{}' -> {}",
            rule.format,
            rule.path,
            rule.name,
            if sandboxed {
                "sandboxed from the next start"
            } else {
                "in process"
            }
        );
    }
    ExitCode::SUCCESS
}

// ---------------------------------------------------------------------------------------------
// Live against export (`--live-export`)

/// Set for the children of a `--live-export` sweep.
const LIVE_EXPORT_ENV: &str = "HYP_SWEEP_LIVE_EXPORT";

/// One plug-in at its default settings, played live and exported as the application does.
///
/// An effect sits on an audio track playing a 220 Hz sine with a noise burst (1 s), then 1.5 s
/// of silence for its tail; an instrument is the first insert of an instrument track playing
/// one held note (A3, 1 s), then the same silence. The session is played through a live
/// [`Engine`](hyperion_engine::Engine) (real-time plan, unpaced device periods, the output
/// shifted by the plan latency the live host reports), then the freewheel steps of the export
/// are taken (transport stops, silent plan, the plan that ran comes back with the processor)
/// and the same instance is compiled offline and rendered. The result row compares:
///
/// - `live/dry`, `export/dry`: residual of the plug-in's output against the track without the
///   plug-in (effects), in dB relative to the dry signal: how much the effect changes the sound;
/// - `export/live`: residual of the export against live, in dB relative to live;
/// - `tail`: level after the input stopped, live and export (dBFS RMS).
///
/// Verdicts: `missing` (live is processed, the export is dry or silent),
/// `differs` (export and live differ by more than -30 dB: time-varying or offline-quality
/// plug-ins land here too, so read the row), `inert` (the default setting does not change the
/// sound), `ok`.
mod live_export {
    use std::fmt::Write as _;
    use std::sync::Arc;

    use hyperion_audio_io::StreamTime;
    use hyperion_core::{AudioBuffer, AudioView, ProcessMode, TimeSignature};
    use hyperion_engine::clip::AudioClipParams;
    use hyperion_engine::midi_clip::{MidiClipDesc, MidiNoteDesc};
    use hyperion_engine::plan::PlanConfig;
    use hyperion_engine::protocol::{Command, Garbage};
    use hyperion_engine::render::{RenderOptions, RenderProgress, render_offline};
    use hyperion_engine::session::{
        AudioClipDesc, InsertDesc, InsertId, InsertInstance, MemoryClipSource, RouteDesc,
        SessionDesc, TrackDesc, TrackId, TrackKind,
    };
    use hyperion_engine::transport::TransportCommand;
    use hyperion_engine::{
        Engine, EngineConfig, EngineHandle, SessionCompiler, SessionPlan, TempoMap,
    };
    use hyperion_plugin_host::PluginInstance;

    use super::{BLOCK, RATE, crashed, finish, popups, say};

    /// Signal (1 s) plus the silence the tail is measured in (1.5 s).
    const SIGNAL: usize = 48_000;
    const FRAMES: usize = SIGNAL + 72_000;
    const TRACK: TrackId = TrackId(1);
    const SLOT: InsertId = InsertId(1);

    fn tempo() -> TempoMap {
        TempoMap::constant(RATE, 120.0, TimeSignature::COMMON)
    }

    /// Stand-in left in the instance while its processor is in a plan.
    struct Silence;

    impl hyperion_core::Processor for Silence {
        fn prepare(
            &mut self,
            _info: &hyperion_core::PrepareInfo,
        ) -> Result<(), hyperion_core::ProcessorError> {
            Ok(())
        }

        fn process(
            &mut self,
            _ctx: &mut hyperion_core::ProcessContext<'_, '_>,
        ) -> hyperion_core::ProcessStatus {
            hyperion_core::ProcessStatus::Continue
        }
    }

    /// [`test_clip`] starting `shift` frames into the timeline (the clip's own content is the
    /// same; the plug-in sees `shift` more frames of silence before it).
    fn shifted_clip(shift: usize) -> AudioClipDesc {
        let mut clip = test_clip();
        clip.params.start_beat = tempo().samples_to_beats(shift as i64);
        clip
    }

    /// The effect session with the clip [`shifted_clip`]`(shift)`.
    fn shifted_session(shift: usize, insert: InsertDesc) -> SessionDesc {
        let mut desc = session(false, Some(insert));
        desc.tracks[0].audio_clips = vec![shifted_clip(shift)];
        desc
    }

    /// White noise at 0.2 for the signal part, then silence: no pitch and no period, so a
    /// cross-correlation finds the delay exactly.
    fn noise_session(insert: Option<InsertDesc>) -> SessionDesc {
        let mut buffer = AudioBuffer::new(2, FRAMES);
        let mut seed = 0x9E37_79B9_u32;
        for i in 0..SIGNAL {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let s = (0.2 * (f64::from(seed) / f64::from(u32::MAX) * 2.0 - 1.0)) as f32;
            buffer.channel_mut(0)[i] = s;
            buffer.channel_mut(1)[i] = s;
        }
        let mut desc = session(false, insert);
        desc.tracks[0].audio_clips = vec![AudioClipDesc {
            params: AudioClipParams {
                start_beat: 0.0,
                length_beats: tempo().samples_to_beats(FRAMES as i64),
                ..AudioClipParams::default()
            },
            source: Arc::new(MemoryClipSource::new(Arc::new(buffer), RATE)),
        }];
        desc
    }

    /// 220 Hz sine at 0.3 with a noise burst at 0.2 in its second quarter, then silence.
    fn test_clip() -> AudioClipDesc {
        let mut buffer = AudioBuffer::new(2, FRAMES);
        let mut seed = 0x2545_F491_u32;
        for ch in 0..2 {
            for (i, s) in buffer.channel_mut(ch)[..SIGNAL].iter_mut().enumerate() {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let noise = if (SIGNAL / 4..SIGNAL / 2).contains(&i) {
                    0.2 * (f64::from(seed) / f64::from(u32::MAX) * 2.0 - 1.0)
                } else {
                    0.0
                };
                let t = i as f64 / RATE;
                *s = (0.3 * (std::f64::consts::TAU * 220.0 * t).sin() + noise) as f32;
            }
        }
        AudioClipDesc {
            params: AudioClipParams {
                start_beat: 0.0,
                length_beats: tempo().samples_to_beats(FRAMES as i64),
                ..AudioClipParams::default()
            },
            source: Arc::new(MemoryClipSource::new(Arc::new(buffer), RATE)),
        }
    }

    fn note_clip() -> MidiClipDesc {
        MidiClipDesc {
            id: 1,
            start_beats: 0.0,
            length_beats: tempo().samples_to_beats(FRAMES as i64),
            notes: vec![MidiNoteDesc {
                start_beats: 0.0,
                length_beats: tempo().samples_to_beats(SIGNAL as i64),
                key: 57,
                velocity: 100,
                ..MidiNoteDesc::default()
            }],
            ..MidiClipDesc::default()
        }
    }

    fn session(instrument: bool, insert: Option<InsertDesc>) -> SessionDesc {
        let mut desc = SessionDesc::with_master();
        let kind = if instrument {
            TrackKind::Instrument
        } else {
            TrackKind::Audio
        };
        let mut track = TrackDesc::new(TRACK, kind, "Sweep");
        if instrument {
            track.midi_clips.push(note_clip());
        } else {
            track.audio_clips.push(test_clip());
        }
        track.inserts.extend(insert);
        desc.tracks.push(track);
        desc.routes.push(RouteDesc::audio(TRACK, TrackId(0)));
        desc
    }

    struct Live {
        engine: Engine,
        control: EngineHandle,
        compiler: SessionCompiler,
        position: u64,
    }

    impl Live {
        /// Plays `desc` from the start through `0..FRAMES` of the timeline; returns the output
        /// from the frame timeline 0 leaves the engine and the plan latency.
        fn play(
            &mut self,
            desc: &SessionDesc,
            idle: &mut dyn FnMut(),
        ) -> Result<([Vec<f32>; 2], usize), String> {
            self.play_from(desc, 0, idle)
        }

        /// [`Self::play`] of `0..FRAMES + skip` with the first `skip` frames dropped.
        fn play_from(
            &mut self,
            desc: &SessionDesc,
            skip: usize,
            idle: &mut dyn FnMut(),
        ) -> Result<([Vec<f32>; 2], usize), String> {
            let plan = self
                .compiler
                .compile(
                    desc,
                    &tempo(),
                    &PlanConfig::for_engine(self.engine.config()),
                )
                .map_err(|e| format!("{e:?}"))?;
            let latency = plan.latency_frames() as usize;
            if self.control.send_session(&mut self.compiler, plan).is_err()
                || self.control.transport(TransportCommand::Locate(0)).is_err()
                || self.control.transport(TransportCommand::Play).is_err()
            {
                return Err("engine queue full".into());
            }
            let mut buffer = AudioBuffer::new(2, BLOCK as usize);
            let mut out = [Vec::new(), Vec::new()];
            while out[0].len() < FRAMES + skip + latency {
                self.block(&mut buffer);
                for (ch, o) in out.iter_mut().enumerate() {
                    o.extend_from_slice(buffer.channel(ch));
                }
                idle();
            }
            for o in &mut out {
                o.drain(..latency + skip);
                o.truncate(FRAMES);
            }
            Ok((out, latency))
        }

        /// Plays the plan already in the engine again from the start (no compile, so no
        /// prepare): what [`Self::play`] returns, with `latency` from that play.
        fn replay(
            &mut self,
            latency: usize,
            idle: &mut dyn FnMut(),
        ) -> Result<[Vec<f32>; 2], String> {
            if self.control.transport(TransportCommand::Stop).is_err()
                || self.control.transport(TransportCommand::Locate(0)).is_err()
                || self.control.transport(TransportCommand::Play).is_err()
            {
                return Err("engine queue full".into());
            }
            let mut buffer = AudioBuffer::new(2, BLOCK as usize);
            let mut out = [Vec::new(), Vec::new()];
            while out[0].len() < FRAMES + latency {
                self.block(&mut buffer);
                for (ch, o) in out.iter_mut().enumerate() {
                    o.extend_from_slice(buffer.channel(ch));
                }
                idle();
            }
            for o in &mut out {
                o.drain(..latency);
                o.truncate(FRAMES);
            }
            Ok(out)
        }

        /// The freewheel's first step: transport stops, a silent plan, the plan that ran is
        /// dropped here (the processor goes home).
        fn step_aside(&mut self) -> Result<(), String> {
            let silent =
                SessionPlan::silent(&PlanConfig::for_engine(self.engine.config()), &tempo());
            let generation = silent.generation();
            if self.control.transport(TransportCommand::Stop).is_err()
                || self.control.send(Command::SetSession(silent)).is_err()
            {
                return Err("engine queue full".into());
            }
            let mut buffer = AudioBuffer::new(2, BLOCK as usize);
            while self.control.shared().session_generation() != generation {
                self.block(&mut buffer);
            }
            while let Some(garbage) = self.control.take_garbage() {
                if let Garbage::Session(plan) = garbage {
                    drop(plan);
                }
            }
            self.compiler.reset();
            Ok(())
        }

        fn block(&mut self, buffer: &mut AudioBuffer) {
            self.engine.run_device_block(
                BLOCK,
                AudioView::empty(),
                buffer.view_mut(),
                StreamTime {
                    sample_position: self.position,
                    host_time_ns: 0,
                    discontinuity: false,
                },
            );
            self.position += u64::from(BLOCK);
        }
    }

    /// Mono sum `(L + R) / 2` of a stereo render.
    fn mono(out: &[Vec<f32>; 2]) -> Vec<f64> {
        out[0]
            .iter()
            .zip(&out[1])
            .map(|(l, r)| (f64::from(*l) + f64::from(*r)) / 2.0)
            .collect()
    }

    fn rms(x: &[f64]) -> f64 {
        (x.iter().map(|s| s * s).sum::<f64>() / x.len().max(1) as f64).sqrt()
    }

    fn db(x: f64) -> f64 {
        20.0 * x.max(1e-12).log10()
    }

    /// Residual of `a` against `b`, in dB relative to `b`.
    fn residual(a: &[f64], b: &[f64]) -> f64 {
        let diff: Vec<f64> = a.iter().zip(b).map(|(x, y)| x - y).collect();
        db(rms(&diff) / rms(b).max(1e-12))
    }

    /// The lag of `a` against `b` (`a[i + lag] ≈ b[i]`) within `±max`, by the largest
    /// cross-correlation over the signal part, and the normalized correlation at that lag.
    fn best_lag(a: &[f64], b: &[f64], max: usize) -> (i64, f64) {
        let n = SIGNAL.min(a.len()).min(b.len());
        let energy = |x: &[f64]| x.iter().map(|s| s * s).sum::<f64>().sqrt();
        let mut best = (0_i64, f64::MIN);
        let max = max as i64;
        let mut lag = -max;
        while lag <= max {
            let mut sum = 0.0;
            for (i, bi) in b[..n].iter().enumerate() {
                let j = i as i64 + lag;
                if j >= 0 && (j as usize) < a.len() {
                    sum += a[j as usize] * bi;
                }
            }
            if sum > best.1 {
                best = (lag, sum);
            }
            // Coarse steps far out, exact near the best one found so far.
            lag += if (lag - best.0).abs() < 64 { 1 } else { 8 };
        }
        let norm = energy(&a[..n]) * energy(&b[..n]);
        (best.0, if norm > 0.0 { best.1 / norm } else { 0.0 })
    }

    /// [`best_lag`] stepping every lag (a noise correlation peak is one sample wide).
    fn exact_lag(a: &[f64], b: &[f64], max: usize) -> (i64, f64) {
        let n = SIGNAL.min(a.len()).min(b.len());
        let energy = |x: &[f64]| x.iter().map(|s| s * s).sum::<f64>().sqrt();
        let mut best = (0_i64, f64::MIN);
        for lag in -(max as i64)..=max as i64 {
            let mut sum = 0.0;
            for (i, bi) in b[..n].iter().enumerate() {
                let j = i as i64 + lag;
                if j >= 0 && (j as usize) < a.len() {
                    sum += a[j as usize] * bi;
                }
            }
            if sum > best.1 {
                best = (lag, sum);
            }
        }
        let norm = energy(&a[..n]) * energy(&b[..n]);
        (best.0, if norm > 0.0 { best.1 / norm } else { 0.0 })
    }

    /// Plan latency of the last export (what the render dropped as lead-in).
    static EXPORT_LATENCY: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    fn export(desc: &SessionDesc, idle: &mut dyn FnMut()) -> Result<[Vec<f32>; 2], String> {
        export_from(desc, 0, idle)
    }

    /// [`export`] of `0..FRAMES + skip` with the first `skip` frames dropped.
    fn export_from(
        desc: &SessionDesc,
        skip: usize,
        idle: &mut dyn FnMut(),
    ) -> Result<[Vec<f32>; 2], String> {
        let plan = SessionCompiler::new()
            .compile(
                desc,
                &tempo(),
                &PlanConfig {
                    sample_rate: RATE,
                    max_block_frames: BLOCK,
                    // `HYP_SWEEP_EXPORT_REALTIME` set: the export plan in real-time mode, to tell
                    // a plug-in's own offline behaviour apart from the host's.
                    mode: if std::env::var_os("HYP_SWEEP_EXPORT_REALTIME").is_some() {
                        ProcessMode::Realtime
                    } else {
                        ProcessMode::Offline
                    },
                },
            )
            .map_err(|e| format!("{e:?}"))?;
        EXPORT_LATENCY.store(plan.latency_frames(), std::sync::atomic::Ordering::Relaxed);
        let options = RenderOptions {
            start: 0,
            end: (FRAMES + skip) as i64,
            block_frames: BLOCK,
            ..RenderOptions::default()
        };
        let mut out = [Vec::with_capacity(FRAMES), Vec::with_capacity(FRAMES)];
        render_offline(plan, &options, &RenderProgress::new(), |view| {
            for (ch, o) in out.iter_mut().enumerate() {
                o.extend_from_slice(view.channel(ch));
            }
            idle();
            Ok::<(), ()>(())
        })
        .map_err(|e| format!("{e:?}"))?;
        for o in &mut out {
            o.drain(..skip.min(o.len()));
        }
        Ok(out)
    }

    pub(super) fn run(mut instance: PluginInstance, check_popups: &dyn Fn(&str)) -> ! {
        let layout = instance.controller.descriptor().layout.clone();
        let instrument = layout.main_input().is_none();
        let processor = std::mem::replace(&mut instance.processor, Box::new(Silence));
        let handle = InsertInstance::new(processor);
        let wet = session(
            instrument,
            Some(InsertDesc::with_instance(
                SLOT,
                handle.clone(),
                layout.clone(),
            )),
        );
        let mut idle = || {
            instance.controller.idle();
            popups::pump_for(std::time::Duration::ZERO);
        };

        say("step\tlive");
        let (engine, control) = Engine::new(EngineConfig {
            sample_rate: RATE,
            max_block_frames: BLOCK,
            ..EngineConfig::default()
        });
        let mut live = Live {
            engine,
            control,
            compiler: SessionCompiler::new(),
            position: 0,
        };
        let (live_out, latency) = live
            .play(&wet, &mut idle)
            .unwrap_or_else(|e| finish("failed", "live", &e));
        say(&format!("latency\t{latency}"));
        check_popups("live");

        say("step\tfreewheel");
        live.step_aside()
            .unwrap_or_else(|e| finish("failed", "freewheel", &e));
        if !handle.is_home() {
            finish("failed", "freewheel", "the live plan kept the processor");
        }

        say("step\texport");
        let exported = export(&wet, &mut idle).unwrap_or_else(|e| finish("failed", "export", &e));
        let export_latency = EXPORT_LATENCY.load(std::sync::atomic::Ordering::Relaxed);

        // Live again after the export, as the application's full sync: tells a plug-in whose
        // second run differs from its first (state kept across a prepare) apart from an
        // export fault.
        say("step\tlive again");
        let (live_again, _) = live
            .play(&wet, &mut idle)
            .unwrap_or_else(|e| finish("failed", "live again", &e));
        live.step_aside()
            .unwrap_or_else(|e| finish("failed", "live again", &e));
        // `HYP_SWEEP_SHIFTS=0,37,...` (effects): export and play again with the clip that many
        // frames later, aligned back to the clip; a plug-in whose output timing depends on how
        // much it processed before the signal shows a lag here without any host change.
        let mut shifts_detail = String::new();
        if !instrument && let Some(list) = std::env::var_os("HYP_SWEEP_SHIFTS") {
            let (l0, e0) = (mono(&live_out), mono(&exported));
            for shift in list
                .to_string_lossy()
                .split(',')
                .filter_map(|s| s.trim().parse::<usize>().ok())
            {
                say(&format!("step\tshift {shift}"));
                let desc = shifted_session(
                    shift,
                    InsertDesc::with_instance(SLOT, handle.clone(), layout.clone()),
                );
                let e_k = export_from(&desc, shift, &mut idle)
                    .unwrap_or_else(|e| finish("failed", "shift export", &e));
                let (l_k, _) = live
                    .play_from(&desc, shift, &mut idle)
                    .unwrap_or_else(|e| finish("failed", "shift live", &e));
                live.step_aside()
                    .unwrap_or_else(|e| finish("failed", "shift live", &e));
                let (e_k, l_k) = (mono(&e_k), mono(&l_k));
                let (el, _) = best_lag(&e_k, &e0, 512);
                let (ll, _) = best_lag(&l_k, &l0, 512);
                let (xl, _) = best_lag(&e_k, &l_k, 512);
                let _ = write!(
                    shifts_detail,
                    ", shift {shift}: export lag {el} ({:.1} dB) live lag {ll} ({:.1} dB) \
                     export/live lag {xl} ({:.1} dB)",
                    residual(&e_k, &e0),
                    residual(&l_k, &l0),
                    residual(&e_k, &l_k),
                );
            }
        }
        // `HYP_SWEEP_REPEAT=N` (effects): N exports in a row of white noise, then N live plays,
        // each one's delay against the dry noise. Every run re-prepares the same instance; a
        // plug-in whose real delay moves with each activation shows a changing lag while its
        // reported latency stays the same.
        if !instrument
            && let Some(n) = std::env::var("HYP_SWEEP_REPEAT")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
        {
            let dry = mono(
                &export(&noise_session(None), &mut || {})
                    .unwrap_or_else(|e| finish("failed", "repeat dry", &e)),
            );
            let wet = noise_session(Some(InsertDesc::with_instance(
                SLOT,
                handle.clone(),
                layout.clone(),
            )));
            let mut lags = String::new();
            for i in 0..n {
                say(&format!("step\trepeat export {i}"));
                let out = mono(
                    &export(&wet, &mut idle).unwrap_or_else(|e| finish("failed", "repeat", &e)),
                );
                let (lag, corr) = exact_lag(&out, &dry, 1024);
                let _ = write!(lags, " e{lag}({corr:.2})");
            }
            for i in 0..n {
                say(&format!("step\trepeat live {i}"));
                let (out, _) = live
                    .play(&wet, &mut idle)
                    .unwrap_or_else(|e| finish("failed", "repeat live", &e));
                live.step_aside()
                    .unwrap_or_else(|e| finish("failed", "repeat live", &e));
                let (lag, corr) = exact_lag(&mono(&out), &dry, 1024);
                let _ = write!(lags, " l{lag}({corr:.2})");
            }
            // Played again without a prepare in between: one compile, then replays.
            say("step\trepeat replay");
            let (out, latency) = live
                .play(&wet, &mut idle)
                .unwrap_or_else(|e| finish("failed", "repeat replay", &e));
            let (lag, corr) = exact_lag(&mono(&out), &dry, 1024);
            let _ = write!(lags, " | p{lag}({corr:.2})");
            for _ in 0..n {
                let out = live
                    .replay(latency, &mut idle)
                    .unwrap_or_else(|e| finish("failed", "repeat replay", &e));
                let (lag, corr) = exact_lag(&mono(&out), &dry, 1024);
                let _ = write!(lags, " r{lag}({corr:.2})");
            }
            live.step_aside()
                .unwrap_or_else(|e| finish("failed", "repeat replay", &e));
            let _ = write!(shifts_detail, ", noise lag per run:{lags}");
        }
        // What the plug-in reports after both runs (a change after a prepare is not in that
        // plan's compensation).
        let reported_after = handle.take().map_or(0, |p| {
            let latency = p.latency_frames();
            instance.processor = p;
            latency
        });
        check_popups("export");
        if instance.controller.is_crashed() {
            finish("crash", "export", "contained (instance disabled)");
        }
        let dry = if instrument {
            None
        } else {
            Some(
                export(&session(false, None), &mut || {})
                    .unwrap_or_else(|e| finish("failed", "dry", &e)),
            )
        };

        let (l, e) = (mono(&live_out), mono(&exported));
        let finite = l.iter().chain(&e).all(|s| s.is_finite());
        let export_vs_live = residual(&e, &l);
        let export_vs_live_again = residual(&e, &mono(&live_again));
        let tail_live = db(rms(&l[SIGNAL..]));
        let tail_export = db(rms(&e[SIGNAL..]));
        let level_live = db(rms(&l[..SIGNAL]));
        let level_export = db(rms(&e[..SIGNAL]));
        let mut detail = format!(
            "{} live {level_live:.1} dBFS, export {level_export:.1} dBFS, export/live \
             {export_vs_live:.1} dB, export/live again {export_vs_live_again:.1} dB, tail live {tail_live:.1} export {tail_export:.1} dBFS, \
             latency live {latency} export {export_latency} reported after {reported_after}",
            if instrument { "instrument" } else { "effect" },
        );
        let silent = level_live < -100.0 && level_export < -100.0;
        if !silent {
            let (lag, corr) = best_lag(&e, &l, 8192);
            detail = format!("{detail}, export lag {lag} (corr {corr:.3})");
        }
        let mut verdict = if !finite {
            "not finite"
        } else if silent {
            "silent"
        } else if rms(&l) > 1e-4 && rms(&e) < 1e-6 {
            "missing"
        } else if export_vs_live > -30.0 {
            "differs"
        } else {
            "ok"
        };
        if let Some(dry) = dry {
            let d = mono(&dry);
            let live_vs_dry = residual(&l, &d);
            let export_vs_dry = residual(&e, &d);
            detail =
                format!("{detail}, live/dry {live_vs_dry:.1} dB, export/dry {export_vs_dry:.1} dB");
            if !silent && std::env::var_os("HYP_SWEEP_SHIFTS").is_some() {
                let (ld, _) = best_lag(&l, &d, 512);
                let (ed, _) = best_lag(&e, &d, 512);
                detail = format!("{detail}, live/dry lag {ld}, export/dry lag {ed}");
            }
            if verdict != "not finite" && verdict != "silent" {
                if live_vs_dry > -40.0 && export_vs_dry < -60.0 {
                    verdict = "missing";
                } else if live_vs_dry < -60.0 && export_vs_dry < -60.0 {
                    verdict = "inert";
                }
            }
        }
        detail.push_str(&shifts_detail);
        crashed(&instance, "export");
        finish(verdict, "", &detail);
    }
}
