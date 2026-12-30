//! Developer tool: measures where a plug-in scan spends its time on a sample of the installed
//! VST3 plug-ins. Runs third-party code in worker processes (never in this process).
//!
//! ```text
//! scan_probe --report <file> [--sample N] [--worker <exe>] [--jobs N] [--timeout SECS]
//!            [--list <file>] [--probe]
//! ```
//!
//! * The sample is every k-th file of the sorted candidate list of the standard VST3 folders,
//!   so the same `--sample` gives the same files on the same installation. `--list` reads the
//!   files from a text file instead (one path per line; an earlier report works: lines whose
//!   last tab-separated field is a path).
//! * Each file runs in its own worker (`scan_worker` next to this example, or `--worker`; the
//!   application's executable works too) with [`TIMING_ENV`] set. The report has, per file, the
//!   wall time seen from here and the worker's own parts; wall minus the worker's total is the
//!   cost of starting and ending the process.
//! * `--probe` asks the worker for the metadata-only probe ([`PROBE_FLAG`]).
//! * `--slow-exit` runs the worker the old way: answer written after the teardown (without it
//!   the worker gets [`FAST_EXIT_FLAG`] and is left to a [`TeardownReaper`] once it has
//!   answered, as from the application).
//! * `--jobs N` runs N workers at a time (at most 4).
//!
//! The console shows numbers only; names and paths go to the report file, which must be outside
//! the repository.
#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::cast_precision_loss,
    reason = "developer tool: console report of small counts"
)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use hyperion_plugin_host::PluginFormatKind;
use hyperion_plugin_host::scan::{
    FAST_EXIT_FLAG, PROBE_FLAG, TIMING_ENV, TeardownReaper, WORKER_FLAG, find_candidates,
    search_folders,
};

struct Row {
    path: PathBuf,
    wall: Duration,
    exit: Option<i32>,
    timed_out: bool,
    /// Answered while still tearing down: left to the reaper.
    cut: bool,
    types: usize,
    /// The step the worker was in when it was killed.
    phase: String,
    /// loadMs, factoryMs, instantiateMs, busesMs, releaseMs, totalMs.
    parts: [Option<u64>; 6],
}

const PARTS: [&str; 6] = [
    "loadMs",
    "factoryMs",
    "instantiateMs",
    "busesMs",
    "releaseMs",
    "totalMs",
];

fn attribute(xml: &str, name: &str) -> Option<u64> {
    let key = format!("{name}=\"");
    let start = xml.find(&key)? + key.len();
    let end = xml[start..].find('"')? + start;
    xml[start..end].parse().ok()
}

fn run_one(
    worker: &Path,
    path: &Path,
    (probe, slow_exit): (bool, bool),
    timeout: Duration,
    index: usize,
    reaper: &TeardownReaper,
) -> Row {
    let output = std::env::temp_dir().join(format!(
        "hyperion-scan-probe-{}-{index}.xml",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&output);
    let mut command = Command::new(worker);
    command
        .arg(WORKER_FLAG)
        .arg("--plugin")
        .arg(path)
        .arg("--format")
        .arg("VST3")
        .arg("--output")
        .arg(&output)
        .env(TIMING_ENV, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if probe {
        command.arg(PROBE_FLAG);
    }
    if !slow_exit {
        command.arg(FAST_EXIT_FLAG);
    }
    let mut row = Row {
        path: path.to_path_buf(),
        wall: Duration::ZERO,
        exit: None,
        timed_out: false,
        cut: false,
        types: 0,
        phase: String::new(),
        parts: [None; 6],
    };
    reaper.wait_for_room(&AtomicBool::new(false));
    let started = Instant::now();
    let Ok(mut child) = command.spawn() else {
        return row;
    };
    let mut answered = false;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                row.exit = status.code();
                break;
            }
            Ok(None) => {}
            Err(_) => break,
        }
        // As the scanner does: the answer is taken when it appears and the worker left to
        // the reaper.
        if !slow_exit && output.is_file() {
            answered = true;
            row.exit = Some(0);
            row.cut = true;
            break;
        }
        if started.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            row.timed_out = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    row.wall = started.elapsed();
    if answered {
        reaper.adopt(child);
    }
    if let Ok(bytes) = std::fs::read(&output) {
        let xml = String::from_utf8_lossy(&bytes);
        row.types = xml.matches("<PLUGIN ").count();
        for (slot, name) in row.parts.iter_mut().zip(PARTS) {
            *slot = attribute(&xml, name);
        }
    }
    let _ = std::fs::remove_file(&output);
    let mut phase = output.into_os_string();
    phase.push(".phase");
    row.phase = std::fs::read_to_string(&phase).unwrap_or_default();
    let _ = std::fs::remove_file(&phase);
    row
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "index into a small list"
    )]
    let index = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[index]
}

fn main() {
    let mut report = None;
    let mut sample = 20usize;
    let mut jobs = 1usize;
    let mut timeout = Duration::from_secs(120);
    let mut worker = None;
    let mut list = None;
    let mut probe = false;
    let mut slow_exit = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().unwrap_or_default();
        match arg.as_str() {
            "--report" => report = Some(PathBuf::from(value())),
            "--sample" => sample = value().parse().unwrap_or(20),
            "--jobs" => jobs = value().parse().unwrap_or(1),
            "--timeout" => timeout = Duration::from_secs(value().parse().unwrap_or(120)),
            "--worker" => worker = Some(PathBuf::from(value())),
            "--list" => list = Some(PathBuf::from(value())),
            "--probe" => probe = true,
            "--slow-exit" => slow_exit = true,
            other => {
                eprintln!("unknown argument {other}");
                std::process::exit(2);
            }
        }
    }
    let Some(report) = report else {
        eprintln!("--report <file> is required");
        std::process::exit(2);
    };
    let worker = worker.unwrap_or_else(|| {
        std::env::current_exe()
            .ok()
            .and_then(|exe| {
                exe.parent()
                    .map(|d| d.join(format!("scan_worker{}", std::env::consts::EXE_SUFFIX)))
            })
            .unwrap_or_default()
    });
    if !worker.is_file() {
        eprintln!("worker executable not found");
        std::process::exit(2);
    }
    let files: Vec<PathBuf> = match list {
        Some(list) => std::fs::read_to_string(list)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.rsplit('\t').next())
            .map(str::trim)
            .filter(|p| p.to_ascii_lowercase().ends_with(".vst3"))
            .map(PathBuf::from)
            .collect(),
        None => {
            let folders: Vec<PathBuf> = search_folders(&[]).into_iter().map(|f| f.path).collect();
            let all = find_candidates(&folders, PluginFormatKind::Vst3);
            let step = (all.len() / sample.max(1)).max(1);
            all.into_iter().step_by(step).take(sample).collect()
        }
    };
    let jobs = jobs.clamp(1, 4);
    let reaper = TeardownReaper::new();
    let started = Instant::now();
    let next = AtomicUsize::new(0);
    let rows: Mutex<Vec<(usize, Row)>> = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..jobs {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(path) = files.get(index) else {
                        break;
                    };
                    let row = run_one(&worker, path, (probe, slow_exit), timeout, index, &reaper);
                    if let Ok(mut rows) = rows.lock() {
                        rows.push((index, row));
                    }
                }
            });
        }
    });
    let elapsed = started.elapsed();
    // The scan is over here; how long the last teardowns go on is noted apart.
    let left = reaper.lingering();
    while reaper.lingering() > 0 {
        std::thread::sleep(Duration::from_millis(100));
    }
    let drained = started.elapsed() - elapsed;
    let mut rows = rows.into_inner().unwrap_or_default();
    rows.sort_by_key(|(index, _)| *index);

    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let mut text = format!(
        "scan_probe: {} files, jobs {jobs}, probe {probe}, wall {:.1} s\n\
         wall_ms\tprocess_ms\tload\tfactory\tinstantiate\tbuses\trelease\ttotal\ttypes\texit\tpath\n",
        rows.len(),
        elapsed.as_secs_f64()
    );
    let mut sums = [0.0f64; 8];
    let mut walls = Vec::new();
    let (mut valid, mut timed_out) = (0, 0);
    for (_, row) in &rows {
        let part = |i: usize| row.parts[i].map_or(-1.0, |v| v as f64);
        let process = row.parts[5].map_or(-1.0, |total| ms(row.wall) - total as f64);
        let cells = [
            ms(row.wall),
            process,
            part(0),
            part(1),
            part(2),
            part(3),
            part(4),
            part(5),
        ];
        if row.parts[5].is_some() {
            for (sum, cell) in sums.iter_mut().zip(cells) {
                *sum += cell;
            }
            valid += 1;
        }
        timed_out += usize::from(row.timed_out);
        walls.push(ms(row.wall));
        for cell in cells {
            let _ = write!(text, "{cell:.0}\t");
        }
        let exit = if row.timed_out {
            format!("timeout in {}", row.phase)
        } else if row.cut {
            "0, tearing down".to_owned()
        } else {
            match row.exit {
                Some(0) => "0".to_owned(),
                Some(code) if !row.phase.is_empty() => format!("{code} in {}", row.phase),
                Some(code) => code.to_string(),
                None => "?".to_owned(),
            }
        };
        let _ = writeln!(text, "{}\t{exit}\t{}", row.types, row.path.display());
    }
    walls.sort_by(f64::total_cmp);
    let n = f64::from(u32::try_from(valid.max(1)).unwrap_or(1));
    let summary = format!(
        "files {} (timed {valid}, timeouts {timed_out}), jobs {jobs}, probe {probe}\n\
         wall total {:.1} s; per file median {:.0} ms, p90 {:.0} ms, max {:.0} ms\n\
         mean of timed files (ms): wall {:.0}, process start+exit {:.0}, module load {:.0}, \
         factory {:.0}, instantiate {:.0}, buses {:.0}, release {:.0}, worker total {:.0}\n",
        rows.len(),
        elapsed.as_secs_f64(),
        percentile(&walls, 0.5),
        percentile(&walls, 0.9),
        percentile(&walls, 1.0),
        sums[0] / n,
        sums[1] / n,
        sums[2] / n,
        sums[3] / n,
        sums[4] / n,
        sums[5] / n,
        sums[6] / n,
        sums[7] / n,
    );
    let summary = format!(
        "{summary}teardown: {left} worker(s) still tearing down at the end, gone after {:.1} s\n",
        drained.as_secs_f64()
    );
    text.push_str(&summary);
    print!("{summary}");
    if let Some(parent) = report.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::write(&report, text).is_err() {
        eprintln!("could not write the report");
        std::process::exit(1);
    }
}
