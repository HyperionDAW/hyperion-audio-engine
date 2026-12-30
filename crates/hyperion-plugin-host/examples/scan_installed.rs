//! Developer tool: scans the VST3 and CLAP plugins installed in the standard folders with the
//! isolated scanner and optionally loads a few of them offline. Executes third-party plugin code;
//! never part of the test suite.
//!
//! ```text
//! scan_installed --report <file> [--jobs N] [--timeout SECS] [--load N] [--load-from <report>]
//! scan_installed --report <file> --retry-from <report> [--timeout SECS]
//! ```
//!
//! * Read-only: nothing is written to plugin folders or the registry by this tool; worker output
//!   files go to the system temporary directory and are removed.
//! * Scanning runs one `scan_worker` process per candidate (built next to this example) with a
//!   watchdog; a plugin that shows a modal dialog during the scan hangs its worker until the
//!   watchdog kills it and is reported as timed out.
//! * `--load N` instantiates up to N valid plugins in this process (inside the crash shield),
//!   prepares them offline, processes silence and a test tone (no audio device), saves their
//!   state and opens and closes their editor in a window shown without activation. A plugin
//!   that opens a top-level window of its own (licence or activation dialog) is closed, listed
//!   and skipped. `--load-from` takes the valid plugins from an earlier report instead of scanning.
//!
//! * `--retry-from` rescans the files of an earlier report that did not scan valid, one at a
//!   time with the given watchdog (600 s for likely containers), and watches the windows the
//!   worker shows meanwhile, to tell slow plugins, dialogs (licence, activation) and silent
//!   hangs apart.
//!
//! The console shows counts only; names and paths go to the `--report` file, which must be
//! outside the repository.
#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::too_many_lines,
    reason = "developer tool: console report and small counts"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hyperion_core::{
    AudioBuffer, EventBuffer, PrepareInfo, ProcessContext, ProcessMode, ProcessStatus,
    TransportInfo,
};
use hyperion_plugin_host::scan::{
    IsolatedScanner, ScanOutcome, ScanStatus, find_candidates, is_hostable_path,
};
use hyperion_plugin_host::{
    ClapFormat, InstantiateConfig, PluginFormat, PluginFormatKind, PluginInstance, Vst3Format,
};

/// Index in discovery order, format, path and outcome of one scanned file.
type Scanned = (usize, PluginFormatKind, PathBuf, ScanOutcome);

struct Options {
    report: PathBuf,
    jobs: usize,
    timeout: Duration,
    load: usize,
    load_from: Option<PathBuf>,
    retry_from: Option<PathBuf>,
}

fn parse_options() -> Result<Options, String> {
    let mut report = None;
    let mut jobs = 2;
    let mut timeout = Duration::from_secs(30);
    let mut load = 0;
    let mut load_from = None;
    let mut retry_from = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--report" => report = Some(PathBuf::from(value()?)),
            "--jobs" => jobs = value()?.parse().map_err(|e| format!("--jobs: {e}"))?,
            "--timeout" => {
                timeout = Duration::from_secs(value()?.parse().map_err(|e| format!("{e}"))?);
            }
            "--retry-from" => retry_from = Some(PathBuf::from(value()?)),
            "--load-from" => load_from = Some(PathBuf::from(value()?)),
            "--load" => load = value()?.parse().map_err(|e| format!("--load: {e}"))?,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(Options {
        report: report.ok_or("--report <file> is required")?,
        jobs: jobs.clamp(1, 4),
        timeout,
        load,
        load_from,
        retry_from,
    })
}

/// Candidates of `format` under `root`: hostable files and bundles (bundles are not entered).
fn candidates(root: &Path, format: PluginFormatKind, out: &mut Vec<PathBuf>) {
    out.extend(
        find_candidates(&[root.to_path_buf()], format)
            .into_iter()
            .filter(|path| is_hostable_path(path, format)),
    );
}

fn format_of(kind: PluginFormatKind) -> Box<dyn PluginFormat> {
    match kind {
        PluginFormatKind::Clap => Box::new(ClapFormat::new()),
        _ => Box::new(Vst3Format::new()),
    }
}

fn main() {
    let options = match parse_options() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    if let Some(from) = &options.retry_from {
        retry_failures(&options, from);
        return;
    }
    let (mut report, valid) = match &options.load_from {
        Some(from) => match std::fs::read_to_string(from) {
            Ok(text) => (String::new(), valid_from_report(&text)),
            Err(e) => {
                eprintln!("{}: {e}", from.display());
                std::process::exit(2);
            }
        },
        None => scan_installed(&options),
    };

    // Offline load of a few valid plugins: those that scanned fastest, half from each format.
    if options.load > 0 {
        let mut picked: Vec<(PluginFormatKind, PathBuf)> = Vec::new();
        for kind in [PluginFormatKind::Vst3, PluginFormatKind::Clap] {
            let mut of_kind: Vec<&Valid> = valid.iter().filter(|v| v.0 == kind).collect();
            of_kind.sort_by(|a, b| a.2.total_cmp(&b.2));
            picked.extend(
                of_kind
                    .into_iter()
                    .take(options.load.div_ceil(2))
                    .map(|v| (v.0, v.1.clone())),
            );
        }
        picked.truncate(options.load);
        let _ = writeln!(report, "\n# load");
        let mut summary: BTreeMap<&'static str, usize> = BTreeMap::new();
        for (n, (kind, path)) in picked.into_iter().enumerate() {
            println!("load #{n} ({kind:?})...");
            let verdict = load_one(kind, &path, &mut report);
            println!("load #{n}: {verdict}");
            save(&options.report, &report);
            *summary.entry(verdict).or_default() += 1;
        }
        println!("load:");
        for (verdict, n) in &summary {
            println!("  {verdict}: {n}");
        }
    }
}

/// Format, path and scan seconds of a plugin file that scanned valid.
type Valid = (PluginFormatKind, PathBuf, f64);

/// The valid entries of a report written by an earlier run.
fn valid_from_report(text: &str) -> Vec<Valid> {
    text.lines()
        .filter_map(|line| {
            let cols: Vec<&str> = line.split('\t').collect();
            let kind = match *cols.first()? {
                "Vst3" => PluginFormatKind::Vst3,
                "Clap" => PluginFormatKind::Clap,
                _ => return None,
            };
            if *cols.get(1)? != ScanStatus::Valid.label() {
                return None;
            }
            let secs = cols.get(2)?.trim_end_matches('s').parse().ok()?;
            Some((kind, PathBuf::from(cols.get(4)?), secs))
        })
        .collect()
}

/// File name of the scan worker built next to this example.
const WORKER_FILE: &str = "scan_worker.exe";

/// The scan worker (exits the process when it is not built).
fn worker_path() -> PathBuf {
    let worker = std::env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.parent()
                .map(|d| d.join(format!("scan_worker{}", std::env::consts::EXE_SUFFIX)))
        })
        .filter(|p| p.is_file());
    let Some(worker) = worker else {
        eprintln!("scan_worker not built next to this example");
        std::process::exit(2);
    };
    worker
}

/// Rescans the files of an earlier report that did not scan valid, one at a time, watching the
/// windows the worker shows, and classifies them.
fn retry_failures(options: &Options, from: &Path) {
    let text = match std::fs::read_to_string(from) {
        Ok(text) => text,
        Err(e) => {
            eprintln!("{}: {e}", from.display());
            std::process::exit(2);
        }
    };
    let failed: Vec<(PluginFormatKind, String, PathBuf)> = text
        .lines()
        .filter_map(|line| {
            let cols: Vec<&str> = line.split('\t').collect();
            let kind = match *cols.first()? {
                "Vst3" => PluginFormatKind::Vst3,
                "Clap" => PluginFormatKind::Clap,
                _ => return None,
            };
            let status = *cols.get(1)?;
            let path = PathBuf::from(*cols.get(4)?);
            (status != ScanStatus::Valid.label()).then(|| (kind, status.to_owned(), path))
        })
        .collect();
    println!(
        "retry: {} files, watchdog {} s (containers 600 s)",
        failed.len(),
        options.timeout.as_secs()
    );
    let scanner = IsolatedScanner::new(worker_path()).with_timeouts(
        options.timeout,
        options.timeout.max(Duration::from_secs(600)),
    );
    let cancel = AtomicBool::new(false);
    let mut report = String::new();
    let mut classes: BTreeMap<(String, String), usize> = BTreeMap::new();
    for (n, (kind, before, path)) in failed.iter().enumerate() {
        let stop = AtomicBool::new(false);
        let seen: Mutex<Vec<(String, String)>> = Mutex::default();
        let outcome = std::thread::scope(|scope| {
            scope.spawn(|| {
                while !stop.load(std::sync::atomic::Ordering::Acquire) {
                    for window in popups::windows_of(WORKER_FILE) {
                        if let Ok(mut seen) = seen.lock()
                            && !seen.contains(&window)
                        {
                            seen.push(window);
                        }
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            });
            let outcome = scanner.scan_file(path, *kind, &cancel);
            stop.store(true, std::sync::atomic::Ordering::Release);
            outcome
        });
        let windows = seen.into_inner().unwrap_or_default();
        let class = classify(&outcome, &windows);
        println!(
            "#{n} {kind:?} {before} -> {class} ({:.1} s)",
            outcome.duration.as_secs_f64()
        );
        *classes.entry((before.clone(), class)).or_default() += 1;
        let _ = writeln!(
            report,
            "{kind:?}\t{before}\t{}\t{:.1}s\t{:?}\t{}\t{}\t{}",
            outcome.status.label(),
            outcome.duration.as_secs_f64(),
            outcome.exit_code,
            outcome.detail,
            windows
                .iter()
                .map(|(class, title)| format!("[{class}] {title}"))
                .collect::<Vec<_>>()
                .join(" | "),
            path.display(),
        );
        save(&options.report, &report);
    }
    println!("classes:");
    for ((before, class), n) in &classes {
        println!("  {before} -> {class}: {n}");
    }
}

/// Category of a rescan, without plugin names.
fn classify(outcome: &ScanOutcome, windows: &[(String, String)]) -> String {
    match outcome.status {
        ScanStatus::Valid => format!(
            "valid with a longer watchdog ({} s bucket)",
            (outcome.duration.as_secs() / 15 + 1) * 15
        ),
        ScanStatus::TimedOut if windows.is_empty() => "timed out, no window".to_owned(),
        ScanStatus::TimedOut => format!(
            "timed out, worker showed {} window(s), classes {}",
            windows.len(),
            windows
                .iter()
                .map(|w| w.0.as_str())
                .collect::<Vec<_>>()
                .join(",")
        ),
        ScanStatus::MissingDependency => {
            // "No loadable plug-in type was returned: plugin load failed: <detail>" -> the kind.
            let reason = outcome.detail.split(": ").nth(1).unwrap_or("no reason");
            let suffix = if windows.is_empty() {
                ""
            } else {
                ", window shown"
            };
            format!("not loadable: {reason}{suffix}")
        }
        other => format!(
            "{}{}",
            other.label(),
            if windows.is_empty() {
                ""
            } else {
                ", window shown"
            }
        ),
    }
}

/// Discovers and scans the installed plugins; returns the report and the valid files.
fn scan_installed(options: &Options) -> (String, Vec<Valid>) {
    let worker = worker_path();

    // Discovery.
    let mut work: Vec<(PluginFormatKind, PathBuf)> = Vec::new();
    for kind in [PluginFormatKind::Vst3, PluginFormatKind::Clap] {
        let mut found = Vec::new();
        for root in format_of(kind).default_search_paths() {
            candidates(&root, kind, &mut found);
        }
        found.sort();
        found.dedup();
        work.extend(found.into_iter().map(|p| (kind, p)));
    }
    println!("candidates: {}", work.len());

    // Isolated scan.
    let scanner = IsolatedScanner::new(worker).with_timeouts(options.timeout, options.timeout * 4);
    let queue = Arc::new(Mutex::new(work.into_iter().enumerate().collect::<Vec<_>>()));
    let results: Arc<Mutex<Vec<Scanned>>> = Arc::default();
    let cancel = Arc::new(AtomicBool::new(false));
    let started = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..options.jobs {
            let (queue, results, cancel, scanner) = (&queue, &results, &cancel, &scanner);
            scope.spawn(move || {
                loop {
                    let next = queue.lock().map(|mut q| q.pop()).ok().flatten();
                    let Some((index, (kind, path))) = next else {
                        break;
                    };
                    let outcome = scanner.scan_file(&path, kind, cancel);
                    if let Ok(mut r) = results.lock() {
                        r.push((index, kind, path, outcome));
                    }
                }
            });
        }
    });
    let elapsed = started.elapsed();
    let mut results = Arc::try_unwrap(results)
        .ok()
        .and_then(|m| m.into_inner().ok())
        .unwrap_or_default();
    results.sort_by_key(|r| r.0);

    let mut counts: BTreeMap<(String, &'static str), usize> = BTreeMap::new();
    let mut types = 0;
    let mut slowest = Duration::ZERO;
    let mut report = String::new();
    for (_, kind, path, outcome) in &results {
        *counts
            .entry((format!("{kind:?}"), outcome.status.label()))
            .or_default() += 1;
        types += outcome.types.len();
        slowest = slowest.max(outcome.duration);
        let _ = writeln!(
            report,
            "{kind:?}\t{}\t{:.1}s\t{}\t{}\t{}",
            outcome.status.label(),
            outcome.duration.as_secs_f64(),
            outcome.types.len(),
            path.display(),
            outcome
                .types
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    println!(
        "scan: {} files in {:.1} s ({} jobs, watchdog {} s), slowest {:.1} s, plugin types {types}",
        results.len(),
        elapsed.as_secs_f64(),
        options.jobs,
        options.timeout.as_secs(),
        slowest.as_secs_f64()
    );
    for ((format, label), n) in &counts {
        println!("  {format} {label}: {n}");
    }

    // Saved now and after every load: a plugin that takes the process down keeps the scan report.
    save(&options.report, &report);
    let valid = results
        .into_iter()
        .filter(|r| r.3.status == ScanStatus::Valid)
        .map(|r| (r.1, r.2, r.3.duration.as_secs_f64()))
        .collect();
    (report, valid)
}

fn save(path: &Path, report: &str) {
    if let Err(e) = std::fs::write(path, report) {
        eprintln!("report: {e}");
        std::process::exit(1);
    }
}

/// Loads, processes offline and opens the editor of the first plugin type in `path`.
fn load_one(kind: PluginFormatKind, path: &Path, report: &mut String) -> &'static str {
    let format = format_of(kind);
    let before = popups::visible_windows();
    let started = Instant::now();
    let result = (|| -> Result<&'static str, String> {
        let descriptors = format.scan(path).map_err(|e| format!("scan: {e}"))?;
        let descriptor = descriptors.first().ok_or("no plugin type")?.clone();
        let mut instance = format
            .instantiate(
                &descriptor,
                &InstantiateConfig {
                    sample_rate: 48_000.0,
                    max_block_frames: 512,
                    layout: None,
                    all_output_buses: false,
                },
            )
            .map_err(|e| format!("instantiate: {e}"))?;
        if popups::close_new(&before) > 0 {
            leak(instance);
            return Ok("skipped: own window (licence/activation?)");
        }
        let status = process_offline(&mut instance).map_err(|e| format!("process: {e}"))?;
        let state = instance
            .controller
            .save_state()
            .map_err(|e| format!("save_state: {e}"))?;
        let editor = if instance.controller.has_editor() {
            popups::with_host_window(|parent| {
                instance
                    .controller
                    .open_editor_scaled(parent, 1.0)
                    .map(|editor| {
                        let size = editor.native_size();
                        drop(editor);
                        size
                    })
            })
            .map_or_else(
                |e| format!("editor: {e}"),
                |(w, h)| format!("editor {w}x{h}"),
            )
        } else {
            "no editor".to_owned()
        };
        let popup = popups::close_new(&before);
        let crashed = instance.controller.is_crashed();
        let _ = writeln!(
            report,
            "{kind:?}\tok\t{:.1}s\t{}\tstatus {status:?}, state {} bytes, {editor}{}{}",
            started.elapsed().as_secs_f64(),
            path.display(),
            state.data.len(),
            if popup > 0 {
                ", closed own windows"
            } else {
                ""
            },
            if crashed { ", CRASHED" } else { "" },
        );
        drop(instance);
        Ok(if crashed {
            "crashed (contained)"
        } else if popup > 0 {
            "ok, opened own windows"
        } else {
            "ok"
        })
    })();
    match result {
        Ok(verdict) => verdict,
        Err(e) => {
            popups::close_new(&before);
            let _ = writeln!(report, "{kind:?}\tfailed\t{}\t{e}", path.display());
            "failed"
        }
    }
}

/// A plugin that showed a dialog is not called again: dropping it could block on the dialog.
fn leak(instance: PluginInstance) {
    std::mem::forget(instance);
}

/// Prepares offline and processes 2 s of silence then 2 s of a test tone; checks the output.
fn process_offline(instance: &mut PluginInstance) -> Result<ProcessStatus, String> {
    const BLOCK: u32 = 512;
    let layout = instance.controller.descriptor().layout.clone();
    instance
        .processor
        .prepare(&PrepareInfo {
            sample_rate: 48_000.0,
            max_block_frames: BLOCK,
            mode: ProcessMode::Offline,
            layout: layout.clone(),
        })
        .map_err(|e| e.to_string())?;
    let mut main = AudioBuffer::new(layout.main_channels().max(2), BLOCK as usize);
    let aux_in: Vec<AudioBuffer> = layout
        .aux_inputs()
        .iter()
        .map(|b| AudioBuffer::new(b.channels(), BLOCK as usize))
        .collect();
    let mut aux_out: Vec<AudioBuffer> = layout
        .aux_outputs()
        .iter()
        .map(|b| AudioBuffer::new(b.channels(), BLOCK as usize))
        .collect();
    let mut events_out = EventBuffer::with_capacity(1024);
    let transport = TransportInfo {
        sample_rate: 48_000.0,
        ..TransportInfo::default()
    };
    let mut last = ProcessStatus::Continue;
    let blocks = 2 * 48_000 / BLOCK as usize * 2;
    for block in 0..blocks {
        for ch in 0..main.num_channels() {
            for (i, s) in main.channel_mut(ch).iter_mut().enumerate() {
                let n = (block * BLOCK as usize + i) as f32;
                *s = if block < blocks / 2 {
                    0.0
                } else {
                    0.25 * (n * 440.0 * std::f32::consts::TAU / 48_000.0).sin()
                };
            }
        }
        events_out.clear();
        let aux_views: Vec<_> = aux_in.iter().map(AudioBuffer::view).collect();
        let mut aux_out_views: Vec<_> = aux_out.iter_mut().map(AudioBuffer::view_mut).collect();
        let mut ctx = ProcessContext {
            frames: BLOCK,
            main: main.view_mut(),
            aux_inputs: &aux_views,
            aux_outputs: &mut aux_out_views,
            events_in: &[],
            events_out: &mut events_out,
            sysex_in: &[],
            transport: &transport,
        };
        last = instance.processor.process(&mut ctx);
        if (0..main.num_channels()).any(|ch| main.channel(ch).iter().any(|s| !s.is_finite())) {
            return Err("non-finite output".to_owned());
        }
        if (block % 16) == 0 {
            instance.controller.idle();
        }
    }
    instance.processor.release();
    Ok(last)
}

#[path = "common/popups.rs"]
mod popups_common;
use popups_common::popups;
