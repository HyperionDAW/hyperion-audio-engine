//! Loading a plug-in once in a sandbox process before the application creates it.
//!
//! The first creation of a plug-in can wait for minutes on work the plug-in itself starts on the
//! plug-in main thread: its factory loads a second library (hundreds of MB outside its
//! `.vst3` file), its constructor reads a sample library (hundreds of files on a mechanical
//! disk), and on Windows the first open of each such file waits until the virus
//! scanner has read it. VST3 and CLAP keep these calls on the main thread, so they cannot move to
//! a worker thread, and the host cannot know beforehand which files they will open.
//!
//! A *rehearsal* finds out by doing it: a sandbox process creates the same class with the same
//! settings while the application's window goes on (the slot shows that it is loading), opens the
//! editor once outside the screen, and ends. Every file it touched is then scanned and in the
//! system's file cache, and the application creates the plug-in and its editor in its own
//! process as before, against warm files. Hosting, sound, state and latency of the instance are
//! exactly those without a rehearsal; nothing of the sandboxed instance is kept, and one that
//! fails changes nothing.
//!
//! The slot waits for the creation only; the editor part goes on behind it, and an editor window
//! opened meanwhile shows its loading ring until it ends ([`Rehearsals::editor_busy`]).
//!
//! [`Rehearsals`] says which modules need one: a module is rehearsed once per version of its file
//! (size and time of change, kept in [`FIRST_LOADS_FILE`] across runs), and again only while
//! that file is slow to open ([`COLD_OPEN`]): it is cold, so its other files are too. With warm
//! files a known module starts no process. One whose rehearsal failed, hung ([`CREATE_LIMIT`])
//! or showed a window of its own (a licence dialog: the sandbox ends at once and the plug-in
//! shows it where the user expects it, in the application) is not rehearsed again until its file
//! changes. A creation that stays slow
//! against warm files is reported apart ([`Created::warm`]): that is the plug-in's own work, and
//! the application's rule for slow creations
//! ([`crate::hosting::SLOW_CREATE_SANDBOX`]) applies to it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::hosting::SandboxSetup;
use crate::{InstantiateConfig, PluginDescriptor, PluginInstance};

/// A module file that takes this long to open is cold: the virus scanner looks at it (0.2 ms
/// when it did before, 1 to 8 s measured when it had not).
pub const COLD_OPEN: Duration = Duration::from_millis(100);

/// Time limit of a rehearsed creation. A cold sample library on a busy mechanical disk took
/// 323 s once; past the limit the application creates the plug-in itself.
pub const CREATE_LIMIT: Duration = Duration::from_secs(300);

/// Environment switch: `0` turns rehearsals off (diagnosis, measurements).
pub const ENV_SWITCH: &str = "HYPERION_PLUGIN_REHEARSAL";

/// `true` unless [`ENV_SWITCH`] is `0`.
#[must_use]
pub fn enabled() -> bool {
    std::env::var(ENV_SWITCH).map_or(true, |v| v.trim() != "0")
}

/// Rehearsals that run at the same time. More would compete for the same disk and scanner, and
/// each one is a process with a plug-in in it.
pub const PARALLEL: usize = 3;

/// The file, beside the sandbox rules file, with the modules rehearsed: one line per module,
/// `<slowest part in milliseconds, or "failed">\t<bytes>\t<time of change>\t<module path>`.
pub const FIRST_LOADS_FILE: &str = "plugin_first_loads.txt";

/// How often a thread that waits its turn looks at its cancel flag.
const TURN_POLL: Duration = Duration::from_millis(20);

/// The first-load list that belongs beside the sandbox rules file `rules_file`.
#[must_use]
pub fn first_loads_file(rules_file: &Path) -> PathBuf {
    rules_file.with_file_name(FIRST_LOADS_FILE)
}

/// Where a module is in this run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// A thread rehearses it now; others that need it wait.
    Running,
    /// Rehearsed, tried, or created here: not again in this run.
    Done,
}

/// Which version of a module file it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    bytes: u64,
    /// Time of change, in seconds since 1970 (0: not known).
    changed: u64,
}

impl Stamp {
    /// Of the library itself: a bundle folder keeps its own time when the library changes.
    fn of(module: &Path) -> Self {
        let library = crate::vst3::module::resolve_binary(module);
        let meta = std::fs::metadata(library.as_deref().unwrap_or(module));
        Self {
            bytes: meta.as_ref().map_or(0, std::fs::Metadata::len),
            changed: meta
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |t| t.as_secs()),
        }
    }
}

/// A module that was rehearsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Known {
    /// Its slowest part (creation or editor); `None`: the rehearsal failed.
    took: Option<Duration>,
    /// The file it was.
    stamp: Stamp,
}

#[derive(Debug, Default)]
struct State {
    /// The file was read.
    loaded: bool,
    known: BTreeMap<PathBuf, Known>,
    stages: BTreeMap<PathBuf, Stage>,
    running: usize,
    /// Modules whose editor part goes on.
    editors: BTreeSet<PathBuf>,
    /// `known` has something the file does not have.
    dirty: bool,
}

#[derive(Debug, Default)]
struct Inner {
    file: Option<PathBuf>,
    state: Mutex<State>,
    turn: Condvar,
}

/// A plug-in a rehearsal created.
#[derive(Debug)]
pub struct Created<T> {
    /// How long the creation took, with the start of the sandbox.
    pub took: Duration,
    /// How long a second one took, against the files the first one warmed (measured only after
    /// a slow first one).
    pub warm: Option<Duration>,
    /// The instance, for the editor part.
    pub instance: T,
}

/// What [`Rehearsals::run`] did.
#[derive(Debug)]
pub enum Rehearsed<T> {
    /// The creation was rehearsed now. The editor part is the caller's next step.
    Now {
        /// [`Created::took`].
        took: Duration,
        /// [`Created::warm`].
        warm: Option<Duration>,
        /// The editor part; dropping it skips it.
        editor: EditorPart<T>,
    },
    /// Not needed: this version was rehearsed before and its file is warm, or the module was
    /// loaded in this run already (also by a rehearsal another thread ran while this one
    /// waited).
    NotNeeded,
    /// The sandbox could not open it, or it showed a window of its own there: the application's
    /// own creation decides.
    Failed,
    /// Stopped by the cancel flag.
    Cancelled,
}

/// Which modules are rehearsed; see the [module docs](self). Clones share one state.
#[derive(Debug, Clone, Default)]
pub struct Rehearsals {
    inner: Arc<Inner>,
}

impl Rehearsals {
    /// Rehearsals that keep what they measure in `file` (`None`: for this run only). The file is
    /// read at the first use, on the thread that uses it.
    #[must_use]
    pub fn new(file: Option<PathBuf>) -> Self {
        Self {
            inner: Arc::new(Inner {
                file,
                ..Inner::default()
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `create` for `module` when it needs a rehearsal, else returns at once. Blocks: call
    /// it on a worker thread. At most [`PARALLEL`] run at a time, and one module once: a second
    /// caller for a module being rehearsed waits for the end of its creation. `cold`: the
    /// module's file was slow to open ([`COLD_OPEN`]), so an earlier rehearsal does not count
    /// (a failed one does).
    /// `create` makes the plug-in in the sandbox, `None` when it failed; it should end soon
    /// after `cancel` is set.
    pub fn run<T>(
        &self,
        module: &Path,
        cold: bool,
        cancel: &AtomicBool,
        create: impl FnOnce() -> Option<Created<T>>,
    ) -> Rehearsed<T> {
        self.read_file();
        let key = crate::hosting::module_key(module);
        let stamp = Stamp::of(module);
        let mut state = self.state();
        loop {
            if cancel.load(Ordering::Acquire) {
                return Rehearsed::Cancelled;
            }
            match state.stages.get(&key) {
                Some(Stage::Done) => return Rehearsed::NotNeeded,
                Some(Stage::Running) => {}
                None => {
                    let settled = state
                        .known
                        .get(&key)
                        .is_some_and(|k| k.stamp == stamp && (!cold || k.took.is_none()));
                    if settled {
                        state.stages.insert(key, Stage::Done);
                        return Rehearsed::NotNeeded;
                    }
                    if state.running < PARALLEL {
                        break;
                    }
                }
            }
            state = self
                .inner
                .turn
                .wait_timeout(state, TURN_POLL)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        state.stages.insert(key.clone(), Stage::Running);
        state.running += 1;
        drop(state);
        // Gives the turn back, also when `create` panics: nobody may wait for it for ever.
        let mut turn = Turn {
            of: self,
            key: key.clone(),
            again: false,
        };
        let Some(created) = create() else {
            // Cancelled: the next slot that wants the module starts over.
            turn.again = cancel.load(Ordering::Acquire);
            if turn.again {
                return Rehearsed::Cancelled;
            }
            self.note(&key, stamp, None);
            drop(turn);
            self.save();
            return Rehearsed::Failed;
        };
        self.note(&key, stamp, Some(created.took));
        // Before the turn ends: whoever sees the creation done also sees the editor part.
        self.state().editors.insert(key.clone());
        let editor = EditorPart {
            of: self.clone(),
            key,
            stamp,
            instance: Some(created.instance),
        };
        drop(turn);
        self.save();
        Rehearsed::Now {
            took: created.took,
            warm: created.warm,
            editor,
        }
    }

    /// The editor part of `module`'s rehearsal goes on: an editor opened now would wait on the
    /// main thread for the same cold files. No file work; cheap enough for every frame.
    #[must_use]
    pub fn editor_busy(&self, module: &Path) -> bool {
        let state = self.state();
        !state.editors.is_empty() && state.editors.contains(&crate::hosting::module_key(module))
    }

    /// Notes that the application created `module` in its own process: nothing is left to rehearse
    /// in this run. Cheap, no file work.
    pub fn note_own_load(&self, module: &Path) {
        self.state()
            .stages
            .insert(crate::hosting::module_key(module), Stage::Done);
    }

    /// Keeps `took` for the module `key`: its slowest part of this version, or its failure.
    fn note(&self, key: &Path, stamp: Stamp, took: Option<Duration>) {
        let mut state = self.state();
        let news = state.known.get(key).is_none_or(|k| {
            k.stamp != stamp || (k.took.is_some() && (took.is_none() || took > k.took))
        });
        if news {
            state.known.insert(key.to_path_buf(), Known { took, stamp });
            state.dirty = true;
        }
    }

    /// Reads the file once.
    fn read_file(&self) {
        let Some(file) = self.inner.file.as_ref() else {
            return;
        };
        if self.state().loaded {
            return;
        }
        let read = parse(&std::fs::read_to_string(file).unwrap_or_default());
        let mut state = self.state();
        if std::mem::replace(&mut state.loaded, true) {
            return;
        }
        for (key, known) in read {
            state.known.entry(key).or_insert(known);
        }
    }

    /// Writes the file when something new was measured. File work: a worker thread.
    pub fn save(&self) {
        /// One writer at a time, each with the whole list.
        static WRITING: Mutex<()> = Mutex::new(());
        let Some(file) = self.inner.file.as_ref() else {
            return;
        };
        self.read_file();
        let _writing = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
        let text = {
            let mut state = self.state();
            if !std::mem::replace(&mut state.dirty, false) {
                return;
            }
            render(&state.known)
        };
        if let Some(dir) = file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // A list that cannot be written, or is read half written, only costs one more rehearsal.
        let part = file.with_extension("txt.part");
        if std::fs::write(&part, text)
            .and_then(|()| std::fs::rename(&part, file))
            .is_err()
        {
            self.state().dirty = true;
        }
    }
}

/// The turn of one running rehearsal; its drop ends it and wakes the waiting threads.
struct Turn<'a> {
    of: &'a Rehearsals,
    key: PathBuf,
    /// The module may be rehearsed again in this run.
    again: bool,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut state = self.of.state();
        state.running = state.running.saturating_sub(1);
        if self.again {
            state.stages.remove(&self.key);
        } else {
            state.stages.insert(self.key.clone(), Stage::Done);
        }
        drop(state);
        self.of.inner.turn.notify_all();
    }
}

/// The editor part of a rehearsal ([`Rehearsed::Now`]).
#[derive(Debug)]
pub struct EditorPart<T> {
    of: Rehearsals,
    key: PathBuf,
    stamp: Stamp,
    instance: Option<T>,
}

impl<T> EditorPart<T> {
    /// Hands the instance to `open`, which opens its editor and closes both; `Some`: how long
    /// the open took. Worker thread.
    pub fn run(mut self, open: impl FnOnce(T) -> Option<Duration>) {
        if let Some(took) = self.instance.take().and_then(open) {
            self.of.note(&self.key, self.stamp, Some(took));
            self.of.save();
        }
    }
}

impl<T> Drop for EditorPart<T> {
    fn drop(&mut self) {
        self.instance = None;
        self.of.state().editors.remove(&self.key);
    }
}

/// Creates the plug-in in a sandbox process, for [`Rehearsals::run`]: `None` when the sandbox
/// could not, there is none, or `cancel` was set (looked at every 20 ms; the process then
/// ends). With `measure_again`, a creation of [`crate::hosting::SLOW_CREATE_SANDBOX`] or longer
/// is timed a second time in a new process. Worker thread: nothing of the plug-in runs in this
/// process, so its main-thread rules are kept inside the sandbox.
#[must_use]
pub fn create(
    descriptor: &PluginDescriptor,
    config: &InstantiateConfig,
    setup: &SandboxSetup,
    measure_again: bool,
    cancel: &AtomicBool,
) -> Option<Created<PluginInstance>> {
    let began = Instant::now();
    let instance = create_once(descriptor, config, setup, cancel)?;
    let took = began.elapsed();
    if !measure_again || took < crate::hosting::SLOW_CREATE_SANDBOX {
        return Some(Created {
            took,
            warm: None,
            instance,
        });
    }
    drop(instance);
    let again = Instant::now();
    let instance = create_once(descriptor, config, setup, cancel)?;
    Some(Created {
        took,
        warm: Some(again.elapsed()),
        instance,
    })
}

#[cfg(all(windows, feature = "sandbox"))]
fn create_once(
    descriptor: &PluginDescriptor,
    config: &InstantiateConfig,
    setup: &SandboxSetup,
    cancel: &AtomicBool,
) -> Option<PluginInstance> {
    let mut sandbox = crate::hosting::sandbox_config(setup, false).ok()?;
    sandbox.open_timeout = CREATE_LIMIT;
    sandbox.open_ceiling = CREATE_LIMIT;
    // The user asked for no window: none may come to the front, and a dialog of the plug-in's
    // own (licence, missing library) belongs in the application, where it is answered once.
    sandbox.unattended = true;
    let (ended, wait) = std::sync::mpsc::channel::<()>();
    let mut open = crate::sandbox::SandboxedFormat::new(descriptor.format, sandbox)
        .open_in_background(
            descriptor,
            config,
            Box::new(move || {
                let _ = ended.send(());
            }),
        )
        .ok()?;
    while !open.is_done() {
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        let _ = wait.recv_timeout(TURN_POLL);
    }
    open.try_finish()?.ok()
}

#[cfg(not(all(windows, feature = "sandbox")))]
fn create_once(
    _descriptor: &PluginDescriptor,
    _config: &InstantiateConfig,
    _setup: &SandboxSetup,
    _cancel: &AtomicBool,
) -> Option<PluginInstance> {
    None
}

/// Opens the editor of a rehearsed instance once outside the screen, closes it and ends the
/// sandbox, for [`EditorPart::run`]. `None` when it has none, the open failed or `cancel` was
/// set.
#[must_use]
pub fn open_editor(mut instance: PluginInstance, cancel: &AtomicBool) -> Option<Duration> {
    if !instance.controller.has_editor() || cancel.load(Ordering::Acquire) {
        return None;
    }
    crate::warmup::rehearse(instance.controller.as_mut(), cancel)
        .ok()
        .flatten()
}

fn parse(text: &str) -> BTreeMap<PathBuf, Known> {
    let line = |line: &str| {
        let mut parts = line.splitn(4, '\t').map(str::trim);
        let took = match parts.next()? {
            "failed" => None,
            ms => Some(Duration::from_millis(ms.parse().ok()?)),
        };
        let stamp = Stamp {
            bytes: parts.next()?.parse().ok()?,
            changed: parts.next()?.parse().ok()?,
        };
        let module = parts.next().filter(|m| !m.is_empty())?;
        Some((
            crate::hosting::module_key(Path::new(module)),
            Known { took, stamp },
        ))
    };
    text.lines().filter_map(line).collect()
}

fn render(known: &BTreeMap<PathBuf, Known>) -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    for (module, Known { took, stamp }) in known {
        let took = took.map_or("failed".to_owned(), |t| t.as_millis().to_string());
        let _ = writeln!(
            text,
            "{took}\t{}\t{}\t{}",
            stamp.bytes,
            stamp.changed,
            module.display()
        );
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    const SLOW: Duration = Duration::from_secs(12);
    const FAST: Duration = Duration::from_millis(90);

    fn never() -> AtomicBool {
        AtomicBool::new(false)
    }

    fn folder(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("hyperion-rehearsal-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// One rehearsal whose creation takes `took` (nothing waits); `true` when it ran.
    fn rehearse(r: &Rehearsals, module: &Path, cold: bool, took: Duration) -> bool {
        let result = r.run(module, cold, &never(), || {
            Some(Created {
                took,
                warm: None,
                instance: (),
            })
        });
        match result {
            Rehearsed::Now { took: said, .. } => {
                assert_eq!(said, took);
                true
            }
            Rehearsed::NotNeeded => false,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_module_is_rehearsed_once_per_version_of_its_file_and_when_it_is_cold() {
        let dir = folder("runs");
        let file = dir.join(FIRST_LOADS_FILE);
        let next = || Rehearsals::new(Some(file.clone()));
        let (slow, fast) = (dir.join("slow.vst3"), dir.join("fast.vst3"));
        std::fs::write(&slow, "1234").unwrap();
        std::fs::write(&fast, "12").unwrap();
        let run = next();
        assert!(rehearse(&run, &slow, false, SLOW));
        assert!(!rehearse(&run, &slow, true, SLOW), "once per run");
        assert!(rehearse(&run, &fast, false, FAST));

        // Warm files: no process in the next runs, also not for the slow one.
        let run = next();
        assert!(!rehearse(&run, &slow, false, FAST));
        assert!(!rehearse(&run, &fast, false, FAST));
        // Cold again, as after a restart of the computer.
        assert!(rehearse(&next(), &slow, true, FAST));

        // An update of the plug-in: another size, or only another time of change.
        std::fs::write(&fast, "123").unwrap();
        assert!(rehearse(&next(), &fast, false, FAST));
        assert!(!rehearse(&next(), &fast, false, FAST));
        let later = std::time::SystemTime::now() + Duration::from_secs(60);
        let library = std::fs::File::options().write(true).open(&fast).unwrap();
        library.set_modified(later).unwrap();
        drop(library);
        assert!(rehearse(&next(), &fast, false, FAST));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_rehearsal_is_not_repeated_until_the_file_changes() {
        let dir = folder("failed");
        let file = dir.join(FIRST_LOADS_FILE);
        let next = || Rehearsals::new(Some(file.clone()));
        let module = dir.join("dialog.vst3");
        std::fs::write(&module, "1").unwrap();
        let failed = next().run(&module, false, &never(), || None::<Created<()>>);
        assert!(matches!(failed, Rehearsed::Failed));
        assert!(
            !rehearse(&next(), &module, true, FAST),
            "also not when cold"
        );
        std::fs::write(&module, "12").unwrap();
        assert!(rehearse(&next(), &module, false, FAST));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_module_loaded_here_first_is_not_rehearsed_in_this_run() {
        let run = Rehearsals::new(None);
        let module = Path::new("here.vst3");
        run.note_own_load(module);
        assert!(!rehearse(&run, module, true, FAST));
        assert!(rehearse(&Rehearsals::new(None), module, false, FAST));
    }

    #[test]
    fn the_editor_part_is_busy_until_it_ends_and_its_time_counts() {
        let dir = folder("editor");
        let file = dir.join(FIRST_LOADS_FILE);
        let module = dir.join("window.vst3");
        std::fs::write(&module, "1").unwrap();
        let run = Rehearsals::new(Some(file.clone()));
        let create = || {
            Some(Created {
                took: FAST,
                warm: None,
                instance: 7,
            })
        };
        let Rehearsed::Now { editor, .. } = run.run(&module, false, &never(), create) else {
            panic!("rehearsed");
        };
        assert!(run.editor_busy(&module));
        assert!(!run.editor_busy(&dir.join("other.vst3")));
        editor.run(|instance| {
            assert_eq!(instance, 7);
            assert!(run.editor_busy(&module));
            Some(SLOW)
        });
        assert!(!run.editor_busy(&module));
        let list = std::fs::read_to_string(&file).unwrap();
        assert!(list.starts_with("12000\t1\t"), "{list}");
        let next = Rehearsals::new(Some(file));
        let Rehearsed::Now { editor, .. } = next.run(&module, true, &never(), create) else {
            panic!("rehearsed again");
        };
        drop(editor);
        assert!(!next.editor_busy(&module), "a skipped part ends too");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_second_slot_waits_for_the_running_rehearsal_and_a_cancelled_one_passes_it_on() {
        let run = Rehearsals::new(None);
        let module = Path::new("both.vst3");
        let ran = AtomicUsize::new(0);
        let (inside_tx, inside) = std::sync::mpsc::channel();
        let cancel = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                run.run(module, false, &cancel, || -> Option<Created<()>> {
                    inside_tx.send(()).unwrap();
                    while !cancel.load(Ordering::Acquire) {
                        std::thread::yield_now();
                    }
                    None
                })
            });
            inside.recv().unwrap();
            let second = scope.spawn(|| {
                run.run(module, false, &never(), || {
                    ran.fetch_add(1, Ordering::AcqRel);
                    Some(Created {
                        took: SLOW,
                        warm: Some(FAST),
                        instance: (),
                    })
                })
            });
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!(ran.load(Ordering::Acquire), 0, "the first one still runs");
            cancel.store(true, Ordering::Release);
            assert!(matches!(first.join().unwrap(), Rehearsed::Cancelled));
            assert!(matches!(
                second.join().unwrap(),
                Rehearsed::Now {
                    warm: Some(FAST),
                    ..
                }
            ));
        });
        assert!(!rehearse(&run, module, true, FAST));
    }

    #[test]
    fn only_a_few_run_at_once_and_a_failure_is_not_repeated() {
        let run = Rehearsals::new(None);
        let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for i in 0..PARALLEL * 3 {
                let (run, now, most) = (&run, &now, &most);
                scope.spawn(move || {
                    let module = format!("m{i}.vst3");
                    run.run(Path::new(&module), false, &never(), || {
                        most.fetch_max(now.fetch_add(1, Ordering::AcqRel) + 1, Ordering::AcqRel);
                        std::thread::sleep(Duration::from_millis(15));
                        now.fetch_sub(1, Ordering::AcqRel);
                        Some(Created {
                            took: FAST,
                            warm: None,
                            instance: (),
                        })
                    });
                });
            }
        });
        assert!(most.load(Ordering::Acquire) <= PARALLEL);
        let bad = Path::new("bad.vst3");
        let failed = run.run(bad, false, &never(), || None::<Created<()>>);
        assert!(matches!(failed, Rehearsed::Failed));
        assert!(!rehearse(&run, bad, true, FAST));
    }

    #[test]
    fn a_damaged_list_reads_as_what_is_left_of_it() {
        let read = parse(
            "12000\t5\t9\tc:\\a.vst3\nrubbish\n7\tx\t1\tb\n\t\t\t\n1\t2\t3\t\nfailed\t3\t4\tc:\\b.vst3\n",
        );
        assert_eq!(read.len(), 2);
        assert_eq!(parse(&render(&read)), read);
    }
}
