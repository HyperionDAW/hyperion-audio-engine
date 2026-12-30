//! Application exit with sandbox processes still around: the shutdown call ends them all, also
//! the spares a project that was still loading had reserved. Its own test binary, because the
//! shutdown closes the process-wide spare pool for good. Also an instance still alive when the
//! process exits: its drop runs after the system ended every other thread.
#![cfg(all(windows, feature = "sandbox"))]
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use hyperion_plugin_host::sandbox::{
    NO_JOB_ENV, PARENT_ENV, SANDBOX_FLAG, SandboxConfig, SandboxedFormat, reserve_spare_workers,
    spare_worker_ids,
};
use hyperion_plugin_host::{
    ClapFormat, InstantiateConfig, PluginFormat, PluginFormatKind, PluginInstance,
};
use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows_sys::Win32::System::JobObjects::IsProcessInJob;
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

#[path = "common/examples.rs"]
#[allow(dead_code, reason = "shared helpers; each test crate uses a subset")]
mod examples;

fn worker() -> PathBuf {
    examples::executable("sandbox_worker")
}

/// Whether process `pid` ends within `wait` (a process already gone counts as ended).
fn ends_within(pid: u32, wait: Duration) -> bool {
    // SAFETY: plain Win32 calls; the handle is closed below.
    unsafe {
        let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if process.is_null() {
            return true;
        }
        let waited = WaitForSingleObject(process, u32::try_from(wait.as_millis()).unwrap());
        CloseHandle(process);
        waited == WAIT_OBJECT_0
    }
}

/// Whether process `pid` runs inside a job (`None` when it cannot be opened).
fn in_job(pid: u32) -> Option<bool> {
    // SAFETY: plain Win32 calls; the handle is closed below.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut inside = 0;
        let ok = IsProcessInJob(process, core::ptr::null_mut(), &raw mut inside);
        CloseHandle(process);
        (ok != 0).then_some(inside != 0)
    }
}

/// A project still loading when the window closed holds a spare reservation: the shutdown ends
/// those spares anyway, and none starts after it.
#[test]
fn shutdown_ends_reserved_spares() {
    let reservation = reserve_spare_workers(&SandboxConfig::new(worker()), 3);
    let until = Instant::now() + Duration::from_secs(20);
    let mut spares = spare_worker_ids();
    while spares.len() < 3 && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
        spares = spare_worker_ids();
    }
    assert_eq!(spares.len(), 3, "spares started: {spares:?}");

    hyperion_plugin_host::hosting::shutdown_background_threads();

    for pid in &spares {
        assert!(
            ends_within(*pid, Duration::from_secs(5)),
            "spare {pid} still runs"
        );
    }
    assert!(spare_worker_ids().is_empty());
    // The reservation ending later starts nothing.
    drop(reservation);
    std::thread::sleep(Duration::from_millis(500));
    assert!(spare_worker_ids().is_empty());
}

/// Set in the child process of [`an_instance_left_to_the_exit_does_not_hold_it`].
const EXIT_CHILD_ENV: &str = "HYPERION_TEST_EXIT_CHILD";
/// File the child writes its sandbox process ids to (space-separated).
const EXIT_PIDS_ENV: &str = "HYPERION_TEST_EXIT_PIDS";

thread_local! {
    static LEFT: std::cell::RefCell<Option<PluginInstance>> = const { std::cell::RefCell::new(None) };
}

/// The child's part: a sandboxed instance kept in a thread-local, then `exit`. The system ends
/// the other threads (the instance's reply thread among them) before the thread-local's
/// destructor drops the instance. Does nothing in a normal test run.
#[test]
fn exit_child() {
    if std::env::var_os(EXIT_CHILD_ENV).is_none() {
        return;
    }
    let descriptor = ClapFormat::new()
        .scan(&examples::library("hyperion_test_clap"))
        .unwrap()
        .into_iter()
        .find(|d| d.name == "HyperION Test CLAP Gain")
        .unwrap();
    let config = InstantiateConfig {
        sample_rate: 48_000.0,
        max_block_frames: 256,
        layout: None,
        all_output_buses: false,
    };
    let (processor, controller) =
        SandboxedFormat::new(PluginFormatKind::Clap, SandboxConfig::new(worker()))
            .instantiate_sandboxed(&descriptor, &config)
            .unwrap();
    // The parent checks that these processes end with this one.
    let mut pids = spare_worker_ids();
    pids.push(controller.process_id());
    // With the job switched off the processes run outside it (in a job only when this process
    // is in one of its own, e.g. its launcher's) and still serve: the instance above opened
    // through one. Otherwise they run inside it.
    let outside = std::env::var_os(NO_JOB_ENV).is_some();
    let expected = if outside {
        in_job(std::process::id())
    } else {
        Some(true)
    };
    for pid in &pids {
        assert_eq!(in_job(*pid), expected, "sandbox process {pid}");
    }
    if let Some(path) = std::env::var_os(EXIT_PIDS_ENV) {
        let text: Vec<String> = pids.iter().map(u32::to_string).collect();
        std::fs::write(path, text.join(" ")).unwrap();
    }
    let instance = PluginInstance {
        processor: Box::new(processor),
        controller: Box::new(controller),
    };
    LEFT.with_borrow_mut(|left| *left = Some(instance));
    std::process::exit(0);
}

/// An instance the application never dropped before exiting: the exit ends (it used to wait
/// forever for the reply thread the system had already ended), and so does every sandbox
/// process it started (none outlives the application to hold the worker executable).
#[test]
fn an_instance_left_to_the_exit_does_not_hold_it() {
    exit_leaves_no_sandbox_process(false);
}

/// The same where the kill-on-exit job cannot be made or joined (switched off here): the
/// sandbox processes run outside it, still serve the plug-in, and end within 5 s of the
/// application because each watches it ([`PARENT_ENV`]).
#[test]
fn without_the_job_sandbox_processes_serve_and_end_with_the_application() {
    exit_leaves_no_sandbox_process(true);
}

fn exit_leaves_no_sandbox_process(no_job: bool) {
    let pids_file = std::env::temp_dir().join(format!(
        "hyperion-exit-child-pids-{}-{no_job}.txt",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&pids_file);
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "exit_child", "--test-threads=1"])
        .env(EXIT_CHILD_ENV, "1")
        .env(EXIT_PIDS_ENV, &pids_file)
        .env_remove(NO_JOB_ENV);
    if no_job {
        command.env(NO_JOB_ENV, "1");
    }
    let mut child = command
        .stdout(std::process::Stdio::null())
        // Kept: a child that ends with a fault at its exit says why on its error output.
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = child.stderr.take().unwrap();
    let (sender, said) = std::sync::mpsc::channel();
    // A sandbox worker that inherited the pipe may hold it open: read on a thread and wait for
    // the text only a short while after the child ended.
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = std::io::Read::read_to_string(&mut err, &mut text);
        let _ = sender.send(text);
    });
    let until = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= until {
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if status.is_none() {
        let _ = child.kill();
    }
    let status = status.expect("the process did not end within 60 s of its exit");
    let text = said
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or_else(|_| "(error output still held open)".to_owned());
    assert_eq!(status.code(), Some(0), "error output of the child:\n{text}");
    let pids = std::fs::read_to_string(&pids_file).expect("the child wrote its sandbox ids");
    let _ = std::fs::remove_file(&pids_file);
    let pids: Vec<u32> = pids
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect();
    assert!(!pids.is_empty());
    for pid in pids {
        assert!(
            ends_within(pid, Duration::from_secs(5)),
            "sandbox process {pid} outlived the application"
        );
    }
}

/// Set in the stand-in application of [`a_sandbox_process_ends_with_its_application_alone`].
const STAND_IN_ENV: &str = "HYPERION_TEST_STAND_IN";

/// The stand-in application: only lives until it is ended. Does nothing in a normal test run.
#[test]
fn stand_in_application() {
    if std::env::var_os(STAND_IN_ENV).is_some() {
        std::thread::sleep(Duration::from_secs(60));
    }
}

/// The parent watch alone: a sandbox process outside any job whose pipes stay open (held by
/// this test) still ends within 5 s once the application it was given ends, and not before.
#[test]
fn a_sandbox_process_ends_with_its_application_alone() {
    let mut stand_in = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "stand_in_application", "--test-threads=1"])
        .env(STAND_IN_ENV, "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut sandbox = std::process::Command::new(worker())
        .arg(SANDBOX_FLAG)
        .env(PARENT_ENV, stand_in.id().to_string())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(1));
    let early = sandbox.try_wait().unwrap();
    stand_in.kill().unwrap();
    let _ = stand_in.wait();
    let until = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = sandbox.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= until {
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    if status.is_none() {
        let _ = sandbox.kill();
        let _ = sandbox.wait();
    }
    assert!(
        early.is_none(),
        "ended while its application ran: {early:?}"
    );
    let status = status.expect("the sandbox process outlived its application by 5 s");
    // `PARENT_GONE_EXIT` in the sandbox host.
    assert_eq!(status.code(), Some(5));
}
