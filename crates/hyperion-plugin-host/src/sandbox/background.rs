//! Short-lived helper threads the sandbox starts and does not wait for at once: a background
//! open and the close of a dropped sandbox. Their handles are kept here so the application's
//! exit ([`crate::hosting::shutdown_background_threads`]) can join them within a time limit
//! instead of leaving them detached (real-time rules, non-RT threads).

use std::sync::{Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How often [`join_within`] looks at threads that are still running.
const POLL: Duration = Duration::from_millis(10);

/// Handles of helper threads that may still be running.
static THREADS: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

fn threads() -> MutexGuard<'static, Vec<JoinHandle<()>>> {
    THREADS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Keeps `handle` for [`join_within`]. Threads that already ended are joined here, so the list
/// only holds the ones still running.
pub(crate) fn keep(handle: JoinHandle<()>) {
    let mut threads = threads();
    reap(&mut threads);
    threads.push(handle);
}

/// Joins the kept threads that have ended.
fn reap(threads: &mut Vec<JoinHandle<()>>) {
    let mut index = 0;
    while index < threads.len() {
        if threads[index].is_finished() {
            let _ = threads.swap_remove(index).join();
        } else {
            index += 1;
        }
    }
}

/// Joins the kept threads, waiting at most `limit` in all. Returns how many are still running
/// when the limit is reached; they stay kept (an open stuck in a plug-in's start, for example)
/// and the process exit ends them.
pub(crate) fn join_within(limit: Duration) -> usize {
    let deadline = Instant::now() + limit;
    loop {
        let left = {
            let mut threads = threads();
            reap(&mut threads);
            threads.len()
        };
        if left == 0 || Instant::now() >= deadline {
            return left;
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    #[test]
    fn kept_threads_are_joined_and_a_stuck_one_only_waits_the_limit() {
        // Other tests may keep threads too, so only this test's stuck thread is counted on.
        let (release, wait) = channel::<()>();
        keep(std::thread::spawn(|| {}));
        keep(std::thread::spawn(move || {
            let _ = wait.recv();
        }));
        let started = Instant::now();
        assert!(join_within(Duration::from_millis(100)) >= 1);
        assert!(started.elapsed() < Duration::from_secs(2));
        release.send(()).unwrap();
        assert_eq!(join_within(Duration::from_secs(5)), 0);
    }
}
