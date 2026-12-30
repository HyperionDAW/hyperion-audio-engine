//! Which candidate a job slot of a scan takes next.
//!
//! Measured on a 100-file sample of a real installation: four plug-ins of one
//! vendor started together all ran into the 45 s first-pass watchdog, while each of them alone
//! scans in 8-40 s (they share the vendor's licence and content checks). The slow retry pass
//! then scanned the 27 cut files one at a time and took about 80 % of the scan. So:
//!
//! - **Vendor rule**: two files of one vendor never run at the same time. The vendor is the
//!   company name in the plug-in binary's version resource, else the vendor folder below the
//!   search folder, else unknown (no rule). Among the files that may start, one of the vendor
//!   with the most files left goes first, so the longest one-at-a-time chain starts early.
//! - **Long queue**: a file whose first attempt timed out is handed over to a queue that runs
//!   with the long watchdog alongside the first pass, at most [`LONG_JOBS`] at a time (one when
//!   free memory is low), under the same vendor rule. Files a scan cache knows as slow start in
//!   that queue. Long work goes first when a long slot is free.
//!
//! Every task runs on one of the scan's job threads, so the scan never runs more workers than
//! its job count.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::PluginFormatKind;

/// Most files with the long watchdog at a time (fewer when free memory is low).
pub(crate) const LONG_JOBS: usize = 2;

/// Below this share of free physical memory (percent) only one long job runs (Windows; other
/// systems do not measure it yet).
#[cfg(windows)]
pub(crate) const LOW_MEMORY_PERCENT: u32 = 20;

/// How often a waiting job slot looks again (cancel, memory).
const WAIT_STEP: Duration = Duration::from_millis(50);

/// Largest version resource read for the company name.
#[cfg(windows)]
const MAX_VERSION_INFO: u32 = 1 << 20;

/// One unit of work: a candidate (by index) and whether it runs with the long watchdog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Task {
    pub(crate) index: usize,
    pub(crate) long: bool,
}

#[derive(Debug)]
struct State {
    first: VecDeque<usize>,
    long: VecDeque<usize>,
    vendors: Vec<Option<String>>,
    /// Vendors with a file running (one entry per running file).
    busy: Vec<String>,
    /// Files per vendor not finished yet.
    left: HashMap<String, usize>,
    running: usize,
    long_running: usize,
}

impl State {
    fn free(&self, index: usize) -> bool {
        self.vendors[index]
            .as_ref()
            .is_none_or(|v| !self.busy.contains(v))
    }

    fn start(&mut self, index: usize, long: bool) -> Task {
        self.running += 1;
        if long {
            self.long_running += 1;
        }
        if let Some(v) = &self.vendors[index] {
            self.busy.push(v.clone());
        }
        Task { index, long }
    }

    fn pick(&mut self, long_cap: usize) -> Option<Task> {
        if self.long_running < long_cap
            && let Some(at) = self.long.iter().position(|&i| self.free(i))
        {
            let index = self.long.remove(at)?;
            return Some(self.start(index, true));
        }
        let mut best: Option<(usize, usize)> = None;
        for (at, &index) in self.first.iter().enumerate() {
            if !self.free(index) {
                continue;
            }
            let weight = self.vendors[index]
                .as_ref()
                .and_then(|v| self.left.get(v))
                .copied()
                .unwrap_or(0);
            if best.is_none_or(|(_, w)| weight > w) {
                best = Some((at, weight));
            }
        }
        let index = self.first.remove(best?.0)?;
        Some(self.start(index, false))
    }

    fn finished(&self) -> bool {
        self.first.is_empty() && self.long.is_empty() && self.running == 0
    }
}

/// The work of one scan's job slots.
#[derive(Debug)]
pub(crate) struct Schedule {
    state: Mutex<State>,
    wake: Condvar,
}

impl Schedule {
    /// `vendors[i]` is candidate `i`'s vendor key (`None`: no rule); candidates with
    /// `long_first[i]` start in the long queue. Both slices are as long as the candidate list.
    pub(crate) fn new(vendors: Vec<Option<String>>, long_first: &[bool]) -> Self {
        let mut left: HashMap<String, usize> = HashMap::new();
        for v in vendors.iter().flatten() {
            *left.entry(v.clone()).or_default() += 1;
        }
        let (long, first): (VecDeque<usize>, VecDeque<usize>) =
            (0..vendors.len()).partition(|&i| long_first.get(i).copied().unwrap_or(false));
        Self {
            state: Mutex::new(State {
                first,
                long,
                vendors,
                busy: Vec::new(),
                left,
                running: 0,
                long_running: 0,
            }),
            wake: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The next task if one may start now, without waiting.
    #[cfg(test)]
    pub(crate) fn try_next(&self, long_cap: usize) -> Option<Task> {
        self.lock().pick(long_cap)
    }

    /// Waits for the next task. `None` once nothing is left (no queued file and none running
    /// that could still be handed over) or as soon as `stop` says so. `long_cap` is asked each
    /// time a long task could start.
    pub(crate) fn next(
        &self,
        stop: &dyn Fn() -> bool,
        long_cap: &dyn Fn() -> usize,
    ) -> Option<Task> {
        let mut state = self.lock();
        loop {
            if stop() {
                self.wake.notify_all();
                return None;
            }
            let cap = if state.long.is_empty() { 0 } else { long_cap() };
            if let Some(task) = state.pick(cap) {
                return Some(task);
            }
            if state.finished() {
                self.wake.notify_all();
                return None;
            }
            state = self
                .wake
                .wait_timeout(state, WAIT_STEP)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Ends `task`. `hand_over`: its file goes to the long queue instead of being finished.
    pub(crate) fn done(&self, task: Task, hand_over: bool) {
        let mut state = self.lock();
        state.running = state.running.saturating_sub(1);
        if task.long {
            state.long_running = state.long_running.saturating_sub(1);
        }
        if let Some(v) = state.vendors[task.index].clone() {
            if let Some(at) = state.busy.iter().position(|b| *b == v) {
                state.busy.swap_remove(at);
            }
            if !hand_over && let Some(n) = state.left.get_mut(&v) {
                *n = n.saturating_sub(1);
            }
        }
        if hand_over {
            state.long.push_back(task.index);
        }
        drop(state);
        self.wake.notify_all();
    }
}

/// A task that is over when this goes, also when its scan panics: the other job slots would
/// wait for it forever.
pub(crate) struct Running<'a> {
    schedule: &'a Schedule,
    task: Task,
    hand_over: bool,
}

impl<'a> Running<'a> {
    pub(crate) fn new(schedule: &'a Schedule, task: Task) -> Self {
        Self {
            schedule,
            task,
            hand_over: false,
        }
    }

    /// Ends the task; its file goes to the long queue.
    pub(crate) fn hand_over(mut self) {
        self.hand_over = true;
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.schedule.done(self.task, self.hand_over);
    }
}

/// Long jobs allowed right now: [`LONG_JOBS`], one when free memory is low (Windows: below
/// `LOW_MEMORY_PERCENT`), never more than `jobs`.
pub(crate) fn long_jobs(jobs: usize) -> usize {
    let cap = if memory_is_low() { 1 } else { LONG_JOBS };
    cap.min(jobs).max(1)
}

#[cfg(windows)]
fn memory_is_low() -> bool {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: MEMORYSTATUSEX is plain data; all-zero is a valid value.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = u32::try_from(std::mem::size_of::<MEMORYSTATUSEX>()).unwrap_or(0);
    // SAFETY: `status` is a valid out-pointer with its length set.
    let ok = unsafe { GlobalMemoryStatusEx(&raw mut status) } != 0;
    ok && status.dwMemoryLoad > 100 - LOW_MEMORY_PERCENT
}

#[cfg(not(windows))]
fn memory_is_low() -> bool {
    false
}

/// The vendor key of a candidate for the vendor rule: `co:<first word of the company name>`
/// from the binary's version resource, else `dir:<vendor folder>` when the candidate lies in a
/// folder below one of `roots`, else `None`.
pub(crate) fn vendor_key(
    candidate: &Path,
    format: PluginFormatKind,
    roots: &[PathBuf],
) -> Option<String> {
    let binary = if format == PluginFormatKind::Vst3 && candidate.is_dir() {
        crate::vst3::module::resolve_binary(candidate).ok()
    } else {
        Some(candidate.to_path_buf())
    };
    if let Some(company) = binary
        .as_deref()
        .and_then(company_name)
        .and_then(|c| company_key(&c))
    {
        return Some(format!("co:{company}"));
    }
    folder_key(candidate, roots).map(|f| format!("dir:{f}"))
}

/// The first word of a company name, lower case, letters and digits only ("Steinberg Media
/// Technologies" and "Steinberg" are one vendor).
fn company_key(company: &str) -> Option<String> {
    let word: String = company
        .split_whitespace()
        .next()?
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    (!word.is_empty()).then_some(word)
}

/// The folder right below the search folder that holds `candidate`, lower case; `None` when
/// the candidate sits in the search folder itself.
fn folder_key(candidate: &Path, roots: &[PathBuf]) -> Option<String> {
    roots.iter().find_map(|root| {
        let rest = candidate.strip_prefix(root).ok()?;
        let mut parts = rest.components();
        let first = parts.next()?;
        parts.next()?;
        Some(first.as_os_str().to_string_lossy().to_lowercase())
    })
}

/// The company name in a binary's version resource (read as data; no code of it runs).
#[cfg(windows)]
fn company_name(binary: &Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
    };
    let wide: Vec<u16> = binary.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut ignored = 0u32;
    // SAFETY: `wide` is NUL-terminated; `ignored` is a valid out-pointer.
    let size = unsafe { GetFileVersionInfoSizeW(wide.as_ptr(), &raw mut ignored) };
    if size == 0 || size > MAX_VERSION_INFO {
        return None;
    }
    // u16 storage keeps the strings inside aligned.
    let mut data = vec![0u16; size.div_ceil(2) as usize];
    // SAFETY: `data` holds at least `size` bytes.
    let ok = unsafe { GetFileVersionInfoW(wide.as_ptr(), 0, size, data.as_mut_ptr().cast()) };
    if ok == 0 {
        return None;
    }
    // The value under `key`: the words from its start to the end of the block, and its length as
    // the resource gives it (bytes for the translation table, characters for a string).
    let query = |key: &str| -> Option<(&[u16], usize)> {
        let key: Vec<u16> = key.encode_utf16().chain(Some(0)).collect();
        let mut value: *mut core::ffi::c_void = std::ptr::null_mut();
        let mut len = 0u32;
        // SAFETY: `data` is the version block filled above; `key` is NUL-terminated; the out
        // pointers are valid. The result is only used as a place in `data` (checked below).
        let found = unsafe {
            VerQueryValueW(
                data.as_ptr().cast(),
                key.as_ptr(),
                &raw mut value,
                &raw mut len,
            )
        };
        if found == 0 {
            return None;
        }
        let at = value.addr().checked_sub(data.as_ptr().addr())?;
        Some((data.get(at / 2..)?, len as usize))
    };
    let mut languages: Vec<String> = Vec::new();
    if let Some((table, bytes)) = query("\\VarFileInfo\\Translation") {
        let pairs = (bytes / 4).min(8);
        languages.extend(
            table
                .chunks_exact(2)
                .take(pairs)
                .map(|pair| format!("{:04x}{:04x}", pair[0], pair[1])),
        );
    }
    languages.extend(["040904b0".to_owned(), "040904e4".to_owned()]);
    languages.iter().find_map(|code| {
        let (text, chars) = query(&format!("\\StringFileInfo\\{code}\\CompanyName"))?;
        // A damaged resource can give a length past its block.
        let name = String::from_utf16_lossy(&text[..chars.min(text.len())])
            .trim_end_matches('\0')
            .trim()
            .to_owned();
        (!name.is_empty()).then_some(name)
    })
}

#[cfg(not(windows))]
fn company_name(_binary: &Path) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(name: &str) -> Option<String> {
        Some(name.to_owned())
    }

    #[test]
    fn two_files_of_one_vendor_never_run_together() {
        let s = Schedule::new(vec![v("a"), v("a"), None], &[false; 3]);
        let first = s.try_next(LONG_JOBS).unwrap();
        assert_eq!(
            first,
            Task {
                index: 0,
                long: false
            }
        );
        // The second file of vendor a waits; the file without a vendor goes.
        assert_eq!(s.try_next(LONG_JOBS).unwrap().index, 2);
        assert_eq!(s.try_next(LONG_JOBS), None);
        s.done(first, false);
        assert_eq!(s.try_next(LONG_JOBS).unwrap().index, 1);
    }

    #[test]
    fn the_vendor_with_most_files_left_starts_first() {
        let s = Schedule::new(vec![v("a"), v("b"), v("b"), v("b")], &[false; 4]);
        assert_eq!(s.try_next(LONG_JOBS).unwrap().index, 1);
        assert_eq!(s.try_next(LONG_JOBS).unwrap().index, 0);
    }

    #[test]
    fn a_handed_over_file_runs_long_and_long_work_goes_first() {
        let s = Schedule::new(vec![v("a"), v("b"), v("c")], &[false; 3]);
        let a = s.try_next(LONG_JOBS).unwrap();
        s.done(a, true);
        assert_eq!(
            s.try_next(LONG_JOBS),
            Some(Task {
                index: 0,
                long: true
            })
        );
        assert_eq!(
            s.try_next(LONG_JOBS).unwrap(),
            Task {
                index: 1,
                long: false
            }
        );
    }

    #[test]
    fn a_task_whose_scan_panics_ends() {
        let s = Schedule::new(vec![v("a"), v("a")], &[false; 2]);
        let task = s.try_next(LONG_JOBS).unwrap();
        let scan = std::panic::AssertUnwindSafe(|| {
            let _running = Running::new(&s, task);
            panic!("scan (expected in this test)");
        });
        assert!(std::panic::catch_unwind(scan).is_err());
        // The vendor is free again, and the scan can end.
        let next = s.try_next(LONG_JOBS).unwrap();
        assert_eq!(next.index, 1);
        Running::new(&s, next).hand_over();
        let long = s.try_next(LONG_JOBS).unwrap();
        assert!(long.long);
        drop(Running::new(&s, long));
        assert_eq!(s.next(&|| false, &|| LONG_JOBS), None);
    }

    #[test]
    fn long_jobs_stay_under_their_cap_and_the_first_pass_goes_on() {
        let s = Schedule::new(
            vec![v("a"), v("b"), v("c"), v("d")],
            &[true, true, false, false],
        );
        assert_eq!(
            s.try_next(1),
            Some(Task {
                index: 0,
                long: true
            })
        );
        // The second long file waits for the long slot; first-pass work does not.
        assert_eq!(
            s.try_next(1),
            Some(Task {
                index: 2,
                long: false
            })
        );
        assert_eq!(
            s.try_next(2),
            Some(Task {
                index: 1,
                long: true
            })
        );
    }

    #[test]
    fn next_waits_for_a_hand_over_and_ends_when_nothing_is_left() {
        let s = Schedule::new(vec![v("a")], &[false]);
        let no_stop = || false;
        let cap = || LONG_JOBS;
        let task = s.next(&no_stop, &cap).unwrap();
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| s.next(&no_stop, &cap));
            std::thread::sleep(Duration::from_millis(120));
            s.done(task, true);
            assert_eq!(
                waiter.join().unwrap(),
                Some(Task {
                    index: 0,
                    long: true
                })
            );
        });
        s.done(
            Task {
                index: 0,
                long: true,
            },
            false,
        );
        assert_eq!(s.next(&no_stop, &cap), None);
    }

    #[test]
    fn a_stop_ends_waiting_slots_at_once() {
        let s = Schedule::new(vec![v("a"), v("a")], &[false; 2]);
        let busy = s.try_next(LONG_JOBS).unwrap();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let stopping = || stop.load(std::sync::atomic::Ordering::Acquire);
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| s.next(&stopping, &|| LONG_JOBS));
            std::thread::sleep(Duration::from_millis(120));
            stop.store(true, std::sync::atomic::Ordering::Release);
            let started = std::time::Instant::now();
            assert_eq!(waiter.join().unwrap(), None);
            assert!(started.elapsed() < Duration::from_secs(1));
        });
        s.done(busy, false);
    }

    #[test]
    fn company_names_and_vendor_folders_give_the_key() {
        assert_eq!(
            company_key("Steinberg Media Technologies").as_deref(),
            Some("steinberg")
        );
        assert_eq!(company_key("Steinberg").as_deref(), Some("steinberg"));
        assert_eq!(company_key("iZotope, Inc.").as_deref(), Some("izotope"));
        assert_eq!(company_key("  "), None);
        let root = PathBuf::from("no-such-root").join("VST3");
        let nested = root.join("Ample Sound").join("ACDD.vst3");
        assert_eq!(
            vendor_key(&nested, PluginFormatKind::Vst3, std::slice::from_ref(&root)).as_deref(),
            Some("dir:ample sound")
        );
        let flat = root.join("AGVC.vst3");
        assert_eq!(
            vendor_key(&flat, PluginFormatKind::Vst3, std::slice::from_ref(&root)),
            None
        );
    }
}
