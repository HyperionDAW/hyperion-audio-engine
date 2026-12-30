//! Developer tool: times a full scan of the installed plug-ins the way the application's scanner
//! window runs it ([`ScanJob`] over [`ScanPlan::standard`], the slow retry, the sandbox rescan,
//! the teardown reaper), and shows where the wall time goes. Runs third-party code in worker
//! processes; never part of the test suite.
//!
//! ```text
//! scan_full --worker <exe> --state <dir> --report <file> [--runs N] [--jobs N] [--refresh]
//!           [--files <list>] [--timeline <file>]
//! ```
//!
//! * `--worker`: the executable that serves `--plugin-scan-worker` (a private copy of the
//!   application works).
//! * `--state`: a fresh folder for the scan cache (as a fresh user root); run 1 is cold, later
//!   runs read the cache the earlier ones wrote, as a second scan in the application does.
//!   `--refresh` scans every file in every run ("rescan verified").
//! * `--files`: scan only the files of a list (one path per line, or an earlier report: the
//!   path is the first tab-separated field that ends in `.vst3` or `.clap`) instead of the
//!   standard folders.
//! * Wall breakdown: every 200 ms the job slots are sorted into scanning, starting a worker,
//!   waiting for a teardown slot ([`hyperion_plugin_host::scan::MAX_LINGERING`] workers still
//!   tearing down), idle with files left, idle at the end (nothing left to hand out) and idle
//!   in a step that is no file's (folder walk, cache load or save); the machine's CPU load is
//!   sampled with it. `--timeline` writes one line per file: when it was taken up, seconds per
//!   step, when it finished.
//! * The console shows counts and times only; names and paths go to `--report` and
//!   `--timeline`, which must be outside the repository.
#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::too_many_lines,
    reason = "developer tool: console report of small counts"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hyperion_plugin_host::PluginFormatKind;
use hyperion_plugin_host::scan::{
    IsolatedScanner, ScanActivity, ScanCallbacks, ScanJob, ScanPlan, ScanProgress, TeardownReaper,
    WorkerStep,
};

const TICK: Duration = Duration::from_millis(200);

/// One file's way through the scan, as the activity callback saw it.
#[derive(Default, Clone)]
struct FileTrace {
    taken: Option<Instant>,
    /// Seconds in each step: waiting for a teardown slot, starting the worker, running.
    steps: [f64; 3],
    last: Option<(usize, Instant)>,
    done: Option<Instant>,
}

/// What the activity callback last said.
#[derive(Default)]
struct Seen {
    in_flight: Vec<(PathBuf, WorkerStep)>,
    detail: Option<String>,
    candidates: usize,
    scanned: usize,
    files: BTreeMap<PathBuf, FileTrace>,
}

const fn step_index(step: WorkerStep) -> usize {
    match step {
        WorkerStep::WaitingForWorker => 0,
        WorkerStep::StartingWorker => 1,
        WorkerStep::Running => 2,
    }
}

impl Seen {
    fn update(&mut self, progress: &ScanProgress, activity: &ScanActivity) {
        let now = Instant::now();
        self.candidates = progress.candidates;
        self.scanned = progress.scanned;
        self.detail.clone_from(&activity.detail);
        for f in &activity.in_flight {
            let trace = self.files.entry(f.path.clone()).or_default();
            trace.taken.get_or_insert(f.started);
            let index = step_index(f.step);
            match trace.last {
                Some((prev, since)) if prev != index => {
                    trace.steps[prev] += (now - since).as_secs_f64();
                    trace.last = Some((index, now));
                }
                None => trace.last = Some((index, f.started)),
                Some(_) => {}
            }
        }
        for (path, _) in &self.in_flight {
            if !activity.in_flight.iter().any(|f| &f.path == path)
                && let Some(trace) = self.files.get_mut(path)
                && trace.done.is_none()
            {
                if let Some((prev, since)) = trace.last {
                    trace.steps[prev] += (now - since).as_secs_f64();
                }
                trace.done = Some(now);
            }
        }
        self.in_flight = activity
            .in_flight
            .iter()
            .map(|f| (f.path.clone(), f.step))
            .collect();
    }
}

/// Job-seconds by what the slots were doing.
#[derive(Default)]
struct Breakdown {
    running: f64,
    starting: f64,
    slot_wait: f64,
    idle_left: f64,
    idle_tail: f64,
    idle_phase: f64,
    /// Job-seconds spent while the machine's CPU was at least 85 % busy.
    loaded: f64,
    cpu_sum: f64,
    cpu_ticks: f64,
    lingering_sum: f64,
    ticks: f64,
}

#[cfg(windows)]
fn cpu_times() -> Option<(u64, u64)> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetSystemTimes;
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut idle, mut kernel, mut user) = (zero, zero, zero);
    // SAFETY: three valid out-pointers to FILETIME values on this stack.
    let ok = unsafe { GetSystemTimes(&raw mut idle, &raw mut kernel, &raw mut user) };
    let n = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    // Kernel time includes idle time.
    (ok != 0).then(|| (n(idle), n(kernel) + n(user)))
}

#[cfg(not(windows))]
fn cpu_times() -> Option<(u64, u64)> {
    None
}

fn read_list(list: &Path) -> Result<Vec<(PathBuf, PluginFormatKind)>, String> {
    let text = std::fs::read_to_string(list).map_err(|e| format!("--files: {e}"))?;
    let mut files: Vec<(PathBuf, PluginFormatKind)> = Vec::new();
    for line in text.lines() {
        let Some(path) = line.split('\t').map(str::trim).find(|f| {
            let lower = f.to_ascii_lowercase();
            lower.ends_with(".vst3") || lower.ends_with(".clap")
        }) else {
            continue;
        };
        let kind = if path.to_ascii_lowercase().ends_with(".clap") {
            PluginFormatKind::Clap
        } else {
            PluginFormatKind::Vst3
        };
        let path = PathBuf::from(path);
        if !files.iter().any(|(p, _)| p == &path) {
            files.push((path, kind));
        }
    }
    Ok(files)
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("scan_full: {e}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<(), String> {
    let mut worker = None;
    let mut state = None;
    let mut report = None;
    let mut timeline = None;
    let mut list = None;
    let mut runs = 1usize;
    let mut jobs = None;
    let mut refresh = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--worker" => worker = Some(PathBuf::from(value()?)),
            "--state" => state = Some(PathBuf::from(value()?)),
            "--report" => report = Some(PathBuf::from(value()?)),
            "--timeline" => timeline = Some(PathBuf::from(value()?)),
            "--files" => list = Some(PathBuf::from(value()?)),
            "--runs" => runs = value()?.parse().map_err(|e| format!("--runs: {e}"))?,
            "--jobs" => jobs = Some(value()?.parse().map_err(|e| format!("--jobs: {e}"))?),
            "--refresh" => refresh = true,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let worker = worker.ok_or("--worker <exe> is required")?;
    let state = state.ok_or("--state <dir> is required")?;
    let report = report.ok_or("--report <file> is required")?;
    let files = list.as_deref().map(read_list).transpose()?;
    std::fs::create_dir_all(&state).map_err(|e| format!("state folder: {e}"))?;
    let reaper = TeardownReaper::new();
    let mut text = String::new();
    let mut lines = String::new();
    for run in 1..=runs.max(1) {
        let mut plan = match &files {
            Some(files) => {
                let mut plan = ScanPlan::with_folders(Vec::new());
                plan.files.clone_from(files);
                plan
            }
            None => ScanPlan::standard(&[]),
        };
        plan.cache = Some(state.join("plugin_scan_cache"));
        plan.refresh = refresh;
        if let Some(jobs) = jobs {
            plan.jobs = jobs;
        }
        let used_jobs = plan.jobs;
        let scanner = IsolatedScanner::new(worker.clone()).with_reaper(reaper.clone());
        let seen = Arc::new(Mutex::new(Seen::default()));
        let callbacks = ScanCallbacks {
            progress: None,
            activity: Some(Box::new({
                let seen = Arc::clone(&seen);
                move |progress, activity| {
                    if let Ok(mut seen) = seen.lock() {
                        seen.update(progress, activity);
                    }
                }
            })),
            file: None,
        };
        let started = Instant::now();
        let job = ScanJob::start_watched(scanner, plan, callbacks).map_err(|e| e.to_string())?;
        let mut b = Breakdown::default();
        let mut last_tick = Instant::now();
        let mut last_cpu = cpu_times();
        let mut cpu_busy = 0.0f64;
        let mut cpu_at = Instant::now();
        while !job.is_done() {
            std::thread::sleep(TICK);
            let now = Instant::now();
            let dt = (now - last_tick).as_secs_f64();
            last_tick = now;
            if now - cpu_at >= Duration::from_secs(1) {
                cpu_at = now;
                let cpu = cpu_times();
                if let (Some((i0, t0)), Some((i1, t1))) = (last_cpu, cpu)
                    && t1 > t0
                {
                    cpu_busy = 1.0 - (i1 - i0) as f64 / (t1 - t0) as f64;
                    b.cpu_sum += cpu_busy;
                    b.cpu_ticks += 1.0;
                }
                last_cpu = cpu;
            }
            let Ok(seen) = seen.lock() else { continue };
            let count = |s: WorkerStep| seen.in_flight.iter().filter(|f| f.1 == s).count() as f64;
            b.running += count(WorkerStep::Running) * dt;
            b.starting += count(WorkerStep::StartingWorker) * dt;
            b.slot_wait += count(WorkerStep::WaitingForWorker) * dt;
            let idle = used_jobs.saturating_sub(seen.in_flight.len()) as f64 * dt;
            let left = seen
                .candidates
                .saturating_sub(seen.scanned + seen.in_flight.len());
            if seen.detail.is_some() || seen.candidates == 0 {
                b.idle_phase += idle;
            } else if left > 0 {
                b.idle_left += idle;
            } else {
                b.idle_tail += idle;
            }
            if cpu_busy >= 0.85 {
                b.loaded += used_jobs as f64 * dt;
            }
            b.lingering_sum += reaper.lingering() as f64;
            b.ticks += 1.0;
        }
        let wall_seen = started.elapsed().as_secs_f64();
        let summary = job.join().ok_or("the scan thread died")?;
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut times: Vec<f64> = Vec::new();
        let mut types = 0usize;
        for file in &summary.files {
            let o = &file.outcome;
            let label = format!(
                "{:?} {}{}",
                file.format,
                o.status.label(),
                if o.is_sandbox_only() {
                    " (sandbox)"
                } else {
                    ""
                }
            );
            *counts.entry(label).or_default() += 1;
            types += o.types.len();
            times.push(o.duration.as_secs_f64());
            let _ = writeln!(
                text,
                "run {run}\t{:?}\t{}\t{:.1}s\t{}\t{}",
                file.format,
                o.status.label(),
                o.duration.as_secs_f64(),
                file.path.display(),
                o.detail.replace(['\t', '\n'], " ")
            );
        }
        if let Ok(seen) = seen.lock() {
            for (path, t) in &seen.files {
                let at = |i: Option<Instant>| i.map_or(-1.0, |i| (i - started).as_secs_f64());
                let _ = writeln!(
                    lines,
                    "run {run}\ttaken {:.1}\twait {:.1}\tstart {:.1}\trun {:.1}\tdone {:.1}\t{}",
                    at(t.taken),
                    t.steps[0],
                    t.steps[1],
                    t.steps[2],
                    at(t.done),
                    path.display()
                );
            }
        }
        times.sort_by(f64::total_cmp);
        let pick = |q: f64| {
            times
                .get(((times.len() as f64 - 1.0) * q).round() as usize)
                .copied()
                .unwrap_or(0.0)
        };
        let sum: f64 = times.iter().sum();
        println!(
            "run {run}: {} files, {types} types, wall {:.1} s, jobs {used_jobs}, file sum {sum:.1} s, \
             median {:.1} s, p90 {:.1} s, max {:.1} s",
            summary.files.len(),
            summary.elapsed.as_secs_f64(),
            pick(0.5),
            pick(0.9),
            pick(1.0),
        );
        let slots = wall_seen * used_jobs as f64;
        let share = |v: f64| if slots > 0.0 { 100.0 * v / slots } else { 0.0 };
        println!(
            "  job-seconds {slots:.0}: running {:.0} ({:.0} %), starting {:.0} ({:.0} %), \
             teardown-slot wait {:.0} ({:.0} %), idle with files left {:.0} ({:.0} %), \
             idle at the end {:.0} ({:.0} %), idle in walk/cache {:.0} ({:.0} %)",
            b.running,
            share(b.running),
            b.starting,
            share(b.starting),
            b.slot_wait,
            share(b.slot_wait),
            b.idle_left,
            share(b.idle_left),
            b.idle_tail,
            share(b.idle_tail),
            b.idle_phase,
            share(b.idle_phase),
        );
        println!(
            "  CPU busy average {:.0} %, job-seconds at CPU >= 85 %: {:.0} ({:.0} %), \
             workers tearing down on average {:.2}",
            if b.cpu_ticks > 0.0 {
                100.0 * b.cpu_sum / b.cpu_ticks
            } else {
                0.0
            },
            b.loaded,
            share(b.loaded),
            if b.ticks > 0.0 {
                b.lingering_sum / b.ticks
            } else {
                0.0
            },
        );
        for (label, n) in counts {
            println!("  {label}: {n}");
        }
    }
    std::fs::write(&report, text).map_err(|e| format!("report: {e}"))?;
    if let Some(timeline) = timeline {
        std::fs::write(&timeline, lines).map_err(|e| format!("timeline: {e}"))?;
    }
    Ok(())
}
