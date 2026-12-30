//! The application side of the measurement: starts workers, follows their journals, keeps the
//! results.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::clock::StepClock;
use super::plan::{self, Preset};
use super::player::{Line, read_input, write_input};
use super::process::WorkerProcess;
use super::{Measurement, Measurements, Outcome, Reason, fingerprint};
use crate::generator::child::{Cleanup, path_arg, unique_stem};
use crate::generator::{MEASURE_FLAG, Role, Sound, WORKER_FLAG};

/// Presets that broke the plug-in one after the other before the rest is given up.
const FAILURES_IN_A_ROW: usize = 5;
/// Silent presets before the rest is given up when nothing of the plug-in was ever heard (its
/// library or licence is missing).
const SILENT_AT_FIRST: usize = 24;
/// Least time between two writes of the results.
const SAVE_EVERY: Duration = Duration::from_secs(5);

/// How long a worker may take. While every processor is busy with something else its time is not
/// counted, up to five times as long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// To start and load the plug-in.
    pub load: Duration,
    /// For one preset.
    pub preset: Duration,
    /// How long a window may block the plug-in.
    pub window: Duration,
    /// Time between two looks at the worker.
    pub poll: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            load: Duration::from_secs(90),
            // Up to half a minute of music, played twice when it was silent.
            preset: Duration::from_secs(60),
            window: Duration::from_secs(5),
            poll: Duration::from_millis(50),
        }
    }
}

/// How [`measure_catalogue`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeasureStatus {
    /// Every preset had a result before.
    UpToDate,
    /// Every preset has a result now.
    Done,
    /// `stop` ended it; the rest is measured by the next call.
    Stopped,
    /// The worker could not be started or the results could not be saved.
    Failed,
}

/// What [`measure_catalogue`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MeasureRun {
    /// How it ended.
    pub status: MeasureStatus,
    /// Presets measured in this call.
    pub measured: usize,
    /// Presets found not measurable in this call.
    pub not_measurable: usize,
}

/// What names a preset within one plug-in.
type Key = (i32, String, String);

fn key(sound: &Sound) -> Key {
    (sound.program, sound.name.clone(), fingerprint(sound))
}

/// The work left in a catalogue.
struct Work {
    /// The earlier results.
    results: Measurements,
    /// The presets without one, in the order they are measured.
    open: Vec<Preset>,
    /// `results` lost some that are not wanted any more.
    pruned: bool,
    /// Presets of the catalogue file itself.
    known: usize,
    /// The plug-in still has to tell its programs.
    list: bool,
}

fn load(catalogue: &Path) -> Option<Work> {
    let mut presets = plan::presets(catalogue)?;
    let mut results = Measurements::read(catalogue, &presets.plugin)
        .unwrap_or_else(|| Measurements::new(presets.plugin.clone()));
    let known = presets.list.len();
    // The catalogue may list one of them with a role of an older rule.
    let listed: HashSet<Key> = presets.list.iter().map(|p| key(&p.sound)).collect();
    presets.list.extend(
        (results.programs.iter().flatten())
            .map(|(index, name)| Preset::program(&presets.plugin, name, *index))
            .filter(|p| !listed.contains(&key(&p.sound))),
    );
    let before = results.entries.len();
    let mut wanted: HashMap<Key, Option<Role>> = presets
        .list
        .iter()
        .map(|p| (key(&p.sound), p.role))
        .collect();
    // What is taken out of `wanted` has a result.
    results.entries.retain(|m| {
        let key = (m.program, m.name.clone(), m.state.clone());
        let covered = wanted
            .get(&key)
            .is_some_and(|role| plan::covers(m.role, *role));
        if covered {
            wanted.remove(&key);
        }
        covered
    });
    presets
        .list
        .retain(|p| wanted.remove(&key(&p.sound)).is_some());
    if results.gave_up.is_some() {
        presets.list.clear();
    }
    Some(Work {
        pruned: results.entries.len() != before,
        list: presets.scanned && results.programs.is_none(),
        open: presets.list,
        known,
        results,
    })
}

/// How many presets of the catalogue file have no result yet. The plug-in's programs without a
/// role are only known after the first run.
pub fn pending(catalogue: &Path) -> usize {
    load(catalogue).map_or(0, |work| work.open.len())
}

/// Forgets which presets were not measurable, so that the next run tries them again: the user
/// asked for a scan and may have installed what was missing.
pub fn try_failed_again(catalogue: &Path) {
    let Some(presets) = plan::presets(catalogue) else {
        return;
    };
    let Some(mut results) = Measurements::read(catalogue, &presets.plugin) else {
        return;
    };
    let before = results.entries.len();
    results.entries.retain(|m| m.measured().is_some());
    if results.gave_up.take().is_some() || results.entries.len() != before {
        // Not written: the old answers stay.
        let _ = results.write(catalogue);
    }
}

/// Measures every preset of the catalogue file that has no result yet, in worker processes of
/// `worker` (the application itself or `hyperion-plugin-scanner`), and saves the results in
/// [`super::file_of`]. Blocks for up to some seconds per preset: run it on a background thread.
///
/// `stop` is asked every [`Limits::poll`]; when it returns true the worker is ended at once and
/// the preset it was playing stays without a result. `progress` gets the presets finished and
/// the presets to do in this call; the first worker may add programs to them. `temp_dir` holds
/// the worker's files.
pub fn measure_catalogue(
    worker: &Path,
    catalogue: &Path,
    temp_dir: &Path,
    limits: &Limits,
    stop: &dyn Fn() -> bool,
    progress: &dyn Fn(usize, usize),
) -> MeasureRun {
    let mut run = MeasureRun {
        status: MeasureStatus::UpToDate,
        measured: 0,
        not_measurable: 0,
    };
    let Some(work) = load(catalogue) else {
        return run;
    };
    if work.open.is_empty() && !work.pruned {
        return run;
    }
    let mut job = Job {
        catalogue,
        progress,
        heard: work.results.entries.iter().any(|m| m.measured().is_some()),
        total: work.open.len(),
        results: work.results,
        known: work.known,
        list: work.list,
        run: &mut run,
        saved: Instant::now(),
        dirty: work.pruned,
        failures: 0,
        silent: 0,
    };
    let status = job.work(worker, temp_dir, limits, stop, work.open);
    let kept = job.save();
    run.status = if kept { status } else { MeasureStatus::Failed };
    run
}

struct Job<'a> {
    catalogue: &'a Path,
    progress: &'a dyn Fn(usize, usize),
    results: Measurements,
    known: usize,
    list: bool,
    total: usize,
    run: &'a mut MeasureRun,
    saved: Instant,
    dirty: bool,
    /// A preset of this plug-in was heard, now or earlier.
    heard: bool,
    /// Presets in a row that broke the plug-in.
    failures: usize,
    /// Silent presets.
    silent: usize,
}

/// How a worker ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// All its presets are done.
    Finished,
    /// It exited; a normal end after a preset that needs a new process included.
    Exited,
    /// The plug-in as a whole cannot be measured.
    Unusable(Reason),
    TimedOut,
    Window,
    Stopped,
    NotStarted,
}

/// One worker's work.
#[derive(Debug, Clone, Copy)]
struct Round {
    end: End,
    /// The plug-in was loaded.
    ready: bool,
    /// Presets with an outcome, from the start of its list.
    done: usize,
    /// It was playing the next one, for this long.
    playing: Option<Duration>,
}

impl Job<'_> {
    fn work(
        &mut self,
        worker: &Path,
        temp_dir: &Path,
        limits: &Limits,
        stop: &dyn Fn() -> bool,
        mut queue: Vec<Preset>,
    ) -> MeasureStatus {
        // A preset that took too long gets a second chance at the end: the computer may just
        // have been busy.
        let mut late: Vec<Preset> = Vec::new();
        let mut last_chance = false;
        let mut failed_loads = 0;
        (self.progress)(0, self.total);
        loop {
            if queue.is_empty() {
                if late.is_empty() {
                    return MeasureStatus::Done;
                }
                queue = std::mem::take(&mut late);
                last_chance = true;
                self.failures = 0;
            }
            let programs = self.results.programs.is_some();
            let round = self.round(worker, temp_dir, limits, stop, &queue);
            queue.drain(..round.done.min(queue.len()));
            if !programs {
                self.add_programs(&mut queue);
            }
            match round.end {
                End::Finished => {}
                End::Stopped => return MeasureStatus::Stopped,
                End::NotStarted => return MeasureStatus::Failed,
                _ if !round.ready => {
                    failed_loads += 1;
                    let reason = match round.end {
                        End::Unusable(reason) => reason,
                        End::Window => Reason::WindowOpened,
                        _ => Reason::LoadFailed,
                    };
                    if reason != Reason::LoadFailed || failed_loads > 1 {
                        self.give_up(&mut queue, &mut late, reason);
                    }
                    continue;
                }
                end => {
                    // Without a preset in play the process ended between two of them (after one
                    // that needed a new process, or on its own).
                    if let (Some(time), false) = (round.playing, queue.is_empty()) {
                        let preset = queue.remove(0);
                        if end == End::TimedOut && !last_chance {
                            self.failures += 1;
                            late.push(preset);
                        } else {
                            let reason = match end {
                                End::TimedOut => Reason::TimedOut,
                                End::Window => Reason::WindowOpened,
                                _ => Reason::Crashed,
                            };
                            let time = u32::try_from(time.as_millis()).unwrap_or(u32::MAX);
                            self.keep(&preset, Outcome::NotMeasurable(reason), time);
                        }
                    } else if round.done == 0 {
                        self.failures += 1;
                    }
                }
            }
            failed_loads = 0;
            if self.hopeless() {
                self.give_up(&mut queue, &mut late, Reason::GaveUp);
            }
        }
    }

    /// Runs one worker on `queue` and keeps the outcomes it writes.
    fn round(
        &mut self,
        worker: &Path,
        temp_dir: &Path,
        limits: &Limits,
        stop: &dyn Fn() -> bool,
        queue: &[Preset],
    ) -> Round {
        let mut round = Round {
            end: End::NotStarted,
            ready: false,
            done: 0,
            playing: None,
        };
        if stop() {
            round.end = End::Stopped;
            return round;
        }
        let input = temp_dir.join(format!("hyperion-measure-{}.xml", unique_stem()));
        let output = input.with_extension("journal");
        let _cleanup = Cleanup(vec![input.clone(), output.clone()]);
        // The worker numbers what it reads: every preset must survive the way through the file.
        if write_input(&input, queue, self.list).is_err()
            || read_input(&input).is_none_or(|(read, _)| read.len() != queue.len())
        {
            return round;
        }
        let args = [
            OsString::from(WORKER_FLAG),
            OsString::from(MEASURE_FLAG),
            path_arg("--input=", &input),
            path_arg("--output=", &output),
        ];
        let Ok(mut process) = WorkerProcess::start(worker, &args) else {
            return round;
        };
        let mut journal = JournalReader::new(output);
        // The current step: loading or one preset.
        let mut step = StepClock::new();
        let mut window_since: Option<Instant> = None;
        let mut programs = Vec::new();
        loop {
            // The exit is asked before the journal is read, so its last lines are not missed.
            let exited = process.exit_code().is_some();
            for line in journal.read() {
                step = StepClock::new();
                window_since = None;
                match line {
                    Line::Program(index, name) => programs.push((index, name)),
                    Line::Ready => {
                        round.ready = true;
                        if self.list {
                            self.list = false;
                            let programs = std::mem::take(&mut programs);
                            self.results.programs = Some(plan::without_role(programs, self.known));
                            self.dirty = true;
                        }
                    }
                    Line::Failed(reason) => {
                        round.end = End::Unusable(reason);
                        return round;
                    }
                    Line::Begin(_) => round.playing = Some(Duration::ZERO),
                    Line::Done(index, time, outcome) => {
                        round.playing = None;
                        if let Some(preset) = queue.get(index) {
                            round.done = index + 1;
                            self.keep(preset, outcome, time);
                        }
                    }
                }
            }
            if round.playing.is_some() {
                round.playing = Some(step.elapsed());
            }
            let window = process.window_visible();
            if !window {
                window_since = None;
            }
            let limit = if round.ready {
                limits.preset
            } else {
                limits.load
            };
            round.end = if round.done >= queue.len() {
                End::Finished
            } else if exited {
                End::Exited
            } else if stop() {
                End::Stopped
            } else if window
                && window_since.get_or_insert_with(Instant::now).elapsed() >= limits.window
            {
                End::Window
            } else if step.is_over(limit, || process.usage()) {
                End::TimedOut
            } else if self.hopeless() {
                // `work` gives the rest up.
                round.playing = None;
                End::Exited
            } else {
                std::thread::sleep(limits.poll);
                continue;
            };
            return round;
        }
    }

    /// Whether trying the rest of the plug-in is a waste of time.
    fn hopeless(&self) -> bool {
        self.failures >= FAILURES_IN_A_ROW || (!self.heard && self.silent >= SILENT_AT_FIRST)
    }

    fn keep(&mut self, preset: &Preset, outcome: Outcome, time_ms: u32) {
        match &outcome {
            Outcome::Measured(_) => {
                self.heard = true;
                self.failures = 0;
                self.run.measured += 1;
            }
            Outcome::NotMeasurable(reason) => {
                match reason {
                    Reason::Refused | Reason::Crashed | Reason::WindowOpened | Reason::TimedOut => {
                        self.failures += 1;
                    }
                    Reason::Silent => {
                        self.silent += 1;
                        self.failures = 0;
                    }
                    _ => {}
                }
                self.run.not_measurable += 1;
            }
        }
        self.results
            .entries
            .push(Measurement::new(preset, outcome, time_ms));
        self.dirty = true;
        (self.progress)(self.run.measured + self.run.not_measurable, self.total);
        if self.saved.elapsed() >= SAVE_EVERY {
            self.save();
        }
    }

    /// Puts the programs the plug-in told for the first time behind the others. A preset of the
    /// catalogue can be among them when its role comes from an older rule.
    fn add_programs(&mut self, queue: &mut Vec<Preset>) {
        let plugin = &self.results.plugin;
        let known: HashSet<Key> = (self.results.entries.iter())
            .map(|m| (m.program, m.name.clone(), m.state.clone()))
            .chain(queue.iter().map(|p| key(&p.sound)))
            .collect();
        let programs = self.results.programs.iter().flatten();
        let new: Vec<Preset> = programs
            .map(|(index, name)| Preset::program(plugin, name, *index))
            .filter(|p| !known.contains(&key(&p.sound)))
            .collect();
        if !new.is_empty() {
            self.total += new.len();
            queue.extend(new);
            (self.progress)(self.run.measured + self.run.not_measurable, self.total);
        }
    }

    /// Leaves the rest without a result.
    fn give_up(&mut self, queue: &mut Vec<Preset>, late: &mut Vec<Preset>, reason: Reason) {
        queue.clear();
        for preset in late.drain(..) {
            // These were tried.
            self.keep(&preset, Outcome::NotMeasurable(Reason::TimedOut), 0);
        }
        self.results.gave_up = Some(reason);
        self.dirty = true;
    }

    fn save(&mut self) -> bool {
        if self.dirty {
            self.dirty = self.results.write(self.catalogue).is_err();
            self.saved = Instant::now();
        }
        !self.dirty
    }
}

/// Reads the complete lines a worker added to its journal.
struct JournalReader {
    path: PathBuf,
    file: Option<File>,
    rest: Vec<u8>,
}

impl JournalReader {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            file: None,
            rest: Vec::new(),
        }
    }

    fn read(&mut self) -> Vec<Line> {
        if self.file.is_none() {
            self.file = File::open(&self.path).ok();
        }
        let Some(file) = &mut self.file else {
            return Vec::new();
        };
        // What was read before an error is kept in `rest`.
        let _ = file.read_to_end(&mut self.rest);
        let Some(end) = self.rest.iter().rposition(|b| *b == b'\n') else {
            return Vec::new();
        };
        let complete: Vec<u8> = self.rest.drain(..=end).collect();
        String::from_utf8_lossy(&complete)
            .lines()
            .filter_map(Line::parse)
            .collect()
    }
}
