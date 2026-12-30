#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::atomic::AtomicUsize;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use super::*;

/// Waits (at most 10 s) until task `id` ended.
fn wait_finished(manager: &TaskManager, id: TaskId) -> TaskProgress {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let p = manager.task_progress(id);
        if p.finished || Instant::now() > deadline {
            return p;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn worker_count_leaves_a_core_free_within_one_and_twelve() {
    assert_eq!(recommended_worker_count(0), 1);
    assert_eq!(recommended_worker_count(1), 1);
    assert_eq!(recommended_worker_count(2), 1);
    assert_eq!(recommended_worker_count(8), 7);
    assert_eq!(recommended_worker_count(13), 12);
    assert_eq!(recommended_worker_count(64), 12);
    let manager = TaskManager::with_workers(3);
    assert_eq!(manager.worker_count(), 3);
}

#[test]
fn a_task_reports_progress_log_and_completion() {
    let manager = TaskManager::with_workers(2);
    let (tx, rx) = channel();
    let (go_tx, go_rx) = channel::<()>();
    let id = manager.start_task(
        "Analyse",
        move |h| {
            h.set_progress(0.25, "file 1");
            h.append_log("first");
            h.append_log("second");
            tx.send(std::thread::current().name().map(str::to_owned))
                .unwrap();
            go_rx.recv().unwrap();
        },
        None,
    );
    assert_ne!(id, INVALID_TASK);
    let thread = rx.recv().unwrap();
    assert_eq!(thread.as_deref(), Some(WORKER_NAME));
    let mid = manager.task_progress(id);
    assert!(mid.running && !mid.finished);
    assert_eq!(mid.name, "Analyse");
    assert_eq!(mid.current_item, "file 1");
    assert!((mid.progress - 0.25).abs() < 1e-6);
    assert_eq!(mid.details, "first\nsecond");
    go_tx.send(()).unwrap();
    let end = wait_finished(&manager, id);
    assert!(end.finished && !end.running && !end.cancelled && !end.failed);
    assert!((end.progress - 1.0).abs() < 1e-6);
    assert_eq!(manager.tasks_snapshot().len(), 1);
    manager.forget_finished_tasks();
    assert!(manager.tasks_snapshot().is_empty());
    assert_eq!(manager.task_progress(id).id, INVALID_TASK);
}

#[test]
fn cancellation_runs_the_callback_and_ends_cancelled() {
    let manager = TaskManager::with_workers(1);
    let calls = Arc::new(AtomicUsize::new(0));
    let (started_tx, started_rx) = channel();
    let c = Arc::clone(&calls);
    let id = manager.start_task(
        "Separate",
        move |h| {
            started_tx.send(()).unwrap();
            while !h.should_cancel() {
                std::thread::sleep(Duration::from_millis(1));
            }
            h.set_progress(0.5, "stopping");
        },
        Some(Box::new(move || {
            c.fetch_add(1, Ordering::SeqCst);
        })),
    );
    started_rx.recv().unwrap();
    manager.cancel_task(id);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "callback ran at once");
    let end = wait_finished(&manager, id);
    assert!(end.cancelled && end.finished && !end.failed);
    assert!((end.progress - 0.5).abs() < 1e-6, "not completed to 1");
    manager.cancel_task(9_999);
}

#[test]
fn a_hook_installed_after_cancellation_runs_immediately() {
    let manager = TaskManager::with_workers(1);
    let calls = Arc::new(AtomicUsize::new(0));
    let (started_tx, started_rx) = channel();
    let (go_tx, go_rx) = channel::<()>();
    let c = Arc::clone(&calls);
    let id = manager.start_task(
        "Late hook",
        move |h| {
            started_tx.send(()).unwrap();
            go_rx.recv().unwrap();
            let c = Arc::clone(&c);
            h.set_cancellation_callback(move || {
                c.fetch_add(1, Ordering::SeqCst);
            });
        },
        None,
    );
    started_rx.recv().unwrap();
    manager.cancel_task(id);
    go_tx.send(()).unwrap();
    wait_finished(&manager, id);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn panics_and_mark_failed_end_failed_and_the_worker_survives() {
    let manager = TaskManager::with_workers(1);
    let a = manager.start_task("Boom", |_| panic!("decoder exploded"), None);
    let b = manager.start_task("Quiet", |_| std::panic::panic_any(7_u8), None);
    let c = manager.start_task("Refused", |h| h.mark_failed("no model"), None);
    let d = manager.start_task("Fine", |_| {}, None);
    let a = wait_finished(&manager, a);
    assert!(a.failed && a.finished);
    assert_eq!(a.details, "decoder exploded");
    let b = wait_finished(&manager, b);
    assert_eq!(b.details, UNKNOWN_FAILURE);
    let c = wait_finished(&manager, c);
    assert!(c.failed);
    assert_eq!(c.current_item, "Failed");
    assert_eq!(c.details, "no model");
    assert!(c.progress.abs() < 1e-6);
    let d = wait_finished(&manager, d);
    assert!(d.finished && !d.failed, "the worker kept running");
}

#[test]
fn shutdown_cancels_drops_queued_tasks_and_refuses_new_ones() {
    let manager = TaskManager::with_workers(1);
    let (started_tx, started_rx) = channel();
    let ran = Arc::new(AtomicBool::new(false));
    let running = manager.start_task(
        "Long",
        move |h| {
            started_tx.send(()).unwrap();
            while !h.should_cancel() {
                std::thread::sleep(Duration::from_millis(1));
            }
        },
        None,
    );
    started_rx.recv().unwrap();
    let r = Arc::clone(&ran);
    let queued = manager.start_task("Queued", move |_| r.store(true, Ordering::SeqCst), None);
    manager.shutdown();
    assert!(!ran.load(Ordering::SeqCst), "a queued task never starts");
    let q = manager.task_progress(queued);
    assert!(q.finished && q.cancelled && !q.running);
    let r = manager.task_progress(running);
    assert!(r.finished && r.cancelled);
    assert_eq!(manager.start_task("Late", |_| {}, None), INVALID_TASK);
    manager.shutdown();
}

#[test]
fn ids_are_unique_and_progress_is_clamped() {
    let manager = TaskManager::with_workers(4);
    let ids: Vec<_> = (0..32)
        .map(|i| {
            manager.start_task(
                &format!("t{i}"),
                |h| {
                    h.set_progress(f32::NAN, "");
                    assert!(h.task_id() != INVALID_TASK);
                },
                None,
            )
        })
        .collect();
    let mut sorted = ids.clone();
    sorted.dedup();
    assert_eq!(sorted.len(), 32);
    for id in ids {
        assert!(!wait_finished(&manager, id).failed);
    }
    let (tx, rx) = channel();
    let id = manager.start_task(
        "clamp",
        move |h| {
            h.set_progress(7.0, "");
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(50));
        },
        None,
    );
    rx.recv().unwrap();
    assert!((manager.task_progress(id).progress - 1.0).abs() < 1e-6);
}

#[test]
fn dropping_still_waits_for_running_tasks_and_after_shutdown_does_nothing() {
    let manager = TaskManager::with_workers(2);
    let (started_tx, started_rx) = channel();
    let ended = Arc::new(AtomicBool::new(false));
    let e = Arc::clone(&ended);
    manager.start_task(
        "Long",
        move |h| {
            started_tx.send(()).unwrap();
            while !h.should_cancel() {
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(Duration::from_millis(20));
            e.store(true, Ordering::SeqCst);
        },
        None,
    );
    started_rx.recv().unwrap();
    drop(manager);
    assert!(
        ended.load(Ordering::SeqCst),
        "drop waited for the running task"
    );

    // Workers already ended by shutdown: the drop afterwards joins nothing and does not panic.
    let manager = TaskManager::with_workers(3);
    manager.shutdown();
    drop(manager);
}

/// Set in the child process of [`a_manager_dropped_at_process_exit_does_not_abort`].
const EXIT_PROBE: &str = "HYP_TASK_EXIT_PROBE";

/// Joins its thread on drop, the way the manager did before it checked for ended workers.
struct PlainJoin(Option<JoinHandle<()>>);

impl Drop for PlainJoin {
    fn drop(&mut self) {
        if let Some(thread) = self.0.take() {
            let _ = thread.join();
        }
    }
}

thread_local! {
    static HELD_MANAGER: std::cell::RefCell<Option<TaskManager>> =
        const { std::cell::RefCell::new(None) };
    static HELD_PLAIN: std::cell::RefCell<Option<PlainJoin>> =
        const { std::cell::RefCell::new(None) };
}

/// The child side of [`a_manager_dropped_at_process_exit_does_not_abort`]: keeps a value with
/// idle threads in a thread local and exits the process, so the OS ends those threads before the
/// value is dropped. Does nothing unless [`EXIT_PROBE`] is set.
#[test]
fn exit_probe() {
    let Ok(mode) = std::env::var(EXIT_PROBE) else {
        return;
    };
    match mode.as_str() {
        "manager" => HELD_MANAGER.with(|held| {
            *held.borrow_mut() = Some(TaskManager::with_workers(2));
        }),
        _ => HELD_PLAIN.with(|held| {
            let thread = std::thread::spawn(|| {
                loop {
                    std::thread::park();
                }
            });
            *held.borrow_mut() = Some(PlainJoin(Some(thread)));
        }),
    }
    std::thread::sleep(Duration::from_millis(100));
    std::process::exit(0);
}

#[cfg(windows)]
#[test]
fn a_manager_dropped_at_process_exit_does_not_abort() {
    if std::env::var_os(EXIT_PROBE).is_some() {
        return;
    }
    let run = |mode: &str| {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "task::tests::exit_probe", "--test-threads=1"])
            .env(EXIT_PROBE, mode)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("the {mode} probe did not exit");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    // The failure this guards against: a plain join of a worker ended at exit aborts.
    let plain = run("plain");
    assert!(!plain.success(), "a plain join at exit aborts: {plain:?}");
    let manager = run("manager");
    assert!(manager.success(), "a manager dropped at exit: {manager:?}");
}

#[test]
fn a_finished_worker_is_joined() {
    let finished = std::thread::spawn(|| {});
    while !finished.is_finished() {
        std::thread::sleep(Duration::from_millis(1));
    }
    join_worker(finished);
}
