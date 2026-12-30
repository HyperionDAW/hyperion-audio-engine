//! Sandboxed editor hosting: the editor of `examples/hyperion_test_clap_window.rs` runs
//! in the sandbox process as a child of a window of this (the application's) process.
//!
//! Checks: the child window belongs to the sandbox process and has the size the plugin reports,
//! host resizes reach it, input posted to it is handled by the sandbox's message loop, closing
//! destroys it, and a fault in its window procedure is contained in the sandbox. Only our own
//! fixture plugin is loaded; windows are shown without activation.
#![cfg(all(windows, feature = "sandbox"))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "test code: small window sizes"
)]

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use hyperion_plugin_host::load_limits::LoadLimits;
use hyperion_plugin_host::sandbox::{SandboxConfig, SandboxedFormat};
use hyperion_plugin_host::{
    ClapFormat, EditorKey, EditorOpenPoll, EditorOpenTicket, HostEvent, InstantiateConfig,
    KeyAnswer, OfferedKey, ParentWindow, PluginController, PluginFormat, PluginFormatKind,
    PluginInstance, PluginState,
};
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GW_CHILD, GetClientRect,
    GetWindow, GetWindowThreadProcessId, IsWindow, MSG, PM_REMOVE, PeekMessageW, PostMessageW,
    RegisterClassExW, SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage, WM_KEYDOWN, WNDCLASSEXW,
    WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW,
};

const MODULE: &str = "hyperion_test_clap_window";
const RESIZABLE: &str = "HyperION Test CLAP Window";
const FIXED: &str = "HyperION Test CLAP Window Fixed";

#[path = "common/examples.rs"]
#[allow(dead_code, reason = "shared helpers; each test crate uses a subset")]
mod examples;

fn worker() -> PathBuf {
    examples::executable("sandbox_worker")
}

/// The window fixture library; a bare `cargo test` does not build examples.
fn fixture_module() -> PathBuf {
    examples::library(MODULE)
}

fn sandboxed(name: &str) -> PluginInstance {
    sandboxed_with(name, SandboxConfig::new(worker()))
}

fn sandboxed_with(name: &str, config: SandboxConfig) -> PluginInstance {
    let module = fixture_module();
    assert!(
        config.worker.is_file(),
        "sandbox worker {} not built: run `cargo build -p hyperion-plugin-host --features sandbox --examples` first",
        config.worker.display()
    );
    let descriptor = ClapFormat::new()
        .scan(&module)
        .unwrap()
        .into_iter()
        .find(|d| d.name == name)
        .unwrap();
    SandboxedFormat::new(PluginFormatKind::Clap, config)
        .instantiate(
            &descriptor,
            &InstantiateConfig {
                sample_rate: 48_000.0,
                max_block_frames: 64,
                layout: None,
                all_output_buses: false,
            },
        )
        .unwrap()
}

/// UTF-16, NUL-terminated.
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// The application's container window, destroyed on drop.
struct HostWindow(HWND);

impl HostWindow {
    fn new() -> Self {
        let class = wide("HyperionSandboxTestHostWindow");
        // SAFETY: the module handle of the test executable.
        let instance = unsafe { GetModuleHandleW(core::ptr::null()) };
        let desc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(DefWindowProcW),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            // SAFETY: an all-zero `WNDCLASSEXW` is a valid "no extra" value for the rest.
            ..unsafe { core::mem::zeroed() }
        };
        // SAFETY: valid class description; registering twice fails harmlessly (tests share it).
        unsafe { RegisterClassExW(&raw const desc) };
        // SAFETY: a top-level window of the registered class on this thread.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                wide("HyperION sandboxed editor test").as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                60,
                60,
                1000,
                800,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                instance,
                core::ptr::null(),
            )
        };
        assert!(!hwnd.is_null(), "host window");
        // SAFETY: our window; shown without taking the user's focus.
        unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
        Self(hwnd)
    }

    fn parent(&self) -> ParentWindow {
        ParentWindow::Win32 {
            hwnd: self.0 as isize,
        }
    }

    /// The first child window (the plugin editor).
    fn child(&self) -> HWND {
        // SAFETY: our window.
        let child = unsafe { GetWindow(self.0, GW_CHILD) };
        assert!(!child.is_null(), "the plugin created a child window");
        child
    }
}

impl Drop for HostWindow {
    fn drop(&mut self) {
        // SAFETY: our window, on its thread.
        unsafe { DestroyWindow(self.0) };
    }
}

fn client_size(hwnd: HWND) -> (u32, u32) {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: a live window and a valid out-pointer.
    assert_ne!(unsafe { GetClientRect(hwnd, &raw mut rect) }, 0);
    (
        (rect.right - rect.left) as u32,
        (rect.bottom - rect.top) as u32,
    )
}

fn owner_process(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    // SAFETY: a live window and a valid out-pointer.
    unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
    pid
}

/// This thread's message loop (the container window's messages; the editor's are the sandbox's).
fn pump() {
    // SAFETY: an all-zero `MSG` is valid output storage.
    let mut msg: MSG = unsafe { core::mem::zeroed() };
    // SAFETY: plain message loop calls on this thread's queue.
    while unsafe { PeekMessageW(&raw mut msg, core::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
        // SAFETY: a message just taken from the queue.
        unsafe {
            TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }
    }
}

/// What the editor recorded (the fixture's state is its log).
fn log(controller: &mut dyn PluginController) -> Vec<String> {
    let state = controller.save_state().unwrap();
    String::from_utf8(state.data)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Pumps this thread and checks `f` until it holds (10 s at most).
fn eventually(mut f: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        pump();
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

#[test]
fn editor_runs_in_the_sandbox_process_inside_the_host_window() {
    let host = HostWindow::new();
    let mut instance = sandboxed(RESIZABLE);
    let controller = instance.controller.as_mut();
    assert!(controller.has_editor());
    let mut editor = controller.open_editor_scaled(host.parent(), 1.5).unwrap();
    let child = host.child();
    // The worker's step times come back with the answer (protocol 19).
    let report = controller.last_editor_open().expect("an open report");
    assert_eq!(report.size, Some(editor.size()));
    assert!(report.sandboxed && report.error.is_none(), "{report:?}");
    assert_eq!(report.visible_child, Some(true), "{report:?}");
    assert!(report.attach > std::time::Duration::ZERO, "{report:?}");
    assert!(report.total >= report.create + report.attach + report.first_size);
    // SAFETY: plain query.
    let me = unsafe { GetCurrentProcessId() };
    assert_ne!(
        owner_process(child),
        me,
        "the editor window is the sandbox's"
    );
    assert_ne!(owner_process(child), 0);

    // Same geometry as in-process hosting (CLAP on Windows: physical pixels).
    assert_eq!(editor.size(), (400, 300));
    assert_eq!(editor.native_size(), (600, 450));
    assert_eq!(client_size(child), (600, 450));
    assert!(editor.can_resize());
    assert_eq!(editor.set_size(500, 400), (500, 400));
    assert_eq!(editor.native_size(), (750, 600));
    assert_eq!(client_size(child), (750, 600));
    assert!(log(controller).contains(&"size 750 600".to_owned()));
    // A CLAP editor takes the wheel from its own window: the question crosses the sandbox and
    // comes back unused.
    assert!(!editor.wheel(1.0));
    // CLAP has no key call: the answer that crosses back says so.
    assert_eq!(
        editor.offer_key(OfferedKey {
            character: Some(' '),
            key: Some(EditorKey::Space),
            ..OfferedKey::default()
        }),
        KeyAnswer::Unsupported
    );

    // Input posted to the editor is handled by the sandbox's message loop.
    // SAFETY: posting to a window of another process is allowed.
    unsafe { PostMessageW(child, WM_KEYDOWN, usize::from(b'A'), 0) };
    assert!(eventually(|| log(controller)
        .iter()
        .any(|e| e == "key 0x41")));
    assert!(log(controller).iter().any(|e| e == "paint"));

    // Closing destroys the child window before the reply.
    drop(editor);
    // SAFETY: plain query.
    assert_eq!(unsafe { IsWindow(child) }, 0, "editor window destroyed");
    assert!(log(controller).contains(&"destroy".to_owned()));
    assert!(!controller.is_crashed());

    // It opens again.
    let editor = controller.open_editor(host.parent()).unwrap();
    assert_eq!(editor.native_size(), (400, 300));
    drop(editor);
}

#[test]
fn fixed_size_sandboxed_editor_keeps_its_size() {
    let host = HostWindow::new();
    let mut instance = sandboxed(FIXED);
    let mut editor = instance
        .controller
        .open_editor_scaled(host.parent(), 1.0)
        .unwrap();
    let child = host.child();
    assert!(!editor.can_resize());
    assert_eq!(editor.set_size(500, 400), (400, 300));
    assert_eq!(client_size(child), (400, 300));
}

/// A hung editor window (Windows' "not responding") is dropped: the sandbox is killed, the
/// instance reports `Crashed`, and a control call waiting on it returns long before its timeout.
#[test]
fn hung_sandboxed_editor_is_dropped() {
    let host = HostWindow::new();
    let mut config = SandboxConfig::new(worker());
    config.call_timeout = Duration::from_secs(60);
    let mut instance = sandboxed_with(RESIZABLE, config);
    let events = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&events);
    instance
        .controller
        .set_host_event_handler(Box::new(move |e| sink.borrow_mut().push(e)));
    let editor = instance
        .controller
        .open_editor_scaled(host.parent(), 1.0)
        .unwrap();
    let child = host.child();
    // Key `H` makes the fixture's window procedure sleep for a minute.
    // SAFETY: posting to a window of another process is allowed.
    unsafe { PostMessageW(child, WM_KEYDOWN, usize::from(b'H'), 0) };
    let start = Instant::now();
    // The first idle waits in its control call; the hang check ends it, not the 60 s timeout.
    let mut crashed = false;
    while start.elapsed() < Duration::from_secs(20) && !crashed {
        pump();
        instance.controller.idle();
        crashed = events
            .borrow()
            .iter()
            .any(|e| matches!(e, HostEvent::Crashed { .. }));
    }
    assert!(crashed, "hung editor detected");
    assert!(
        start.elapsed() < Duration::from_secs(15),
        "{:?}",
        start.elapsed()
    );
    assert!(instance.controller.is_crashed());
    // The sandbox's window is gone with its process; this process's window is fine.
    assert!(eventually(|| {
        // SAFETY: plain query.
        unsafe { IsWindow(child) == 0 }
    }));
    // SAFETY: plain query.
    assert_ne!(unsafe { IsWindow(host.0) }, 0);
    drop(editor);
    drop(host);
    drop(instance);
}

/// An editor that stops answering while its plug-in loads (a sampler that reads its library
/// on its window's thread) is waited for up to the load limit, not dropped after Windows' 5 s;
/// the application's idle does not wait for it. One that never answers still ends.
#[test]
fn a_loading_editor_gets_the_load_limit_without_holding_up_idle() {
    let host = HostWindow::new();
    let limit = Duration::from_secs(9);
    let mut config = SandboxConfig::new(worker());
    config.call_timeout = Duration::from_secs(60);
    config.load_limits = Some(LoadLimits {
        base: limit,
        ceiling: limit,
        ..LoadLimits::default()
    });
    let mut instance = sandboxed_with(RESIZABLE, config);
    let editor = instance
        .controller
        .open_editor_scaled(host.parent(), 1.0)
        .unwrap();
    // SAFETY: posting to a window of another process is allowed.
    unsafe { PostMessageW(host.child(), WM_KEYDOWN, usize::from(b'H'), 0) };
    let start = Instant::now();
    let mut slowest = Duration::ZERO;
    while !instance.controller.is_crashed() && start.elapsed() < Duration::from_secs(30) {
        pump();
        let before = Instant::now();
        instance.controller.idle();
        slowest = slowest.max(before.elapsed());
        std::thread::sleep(Duration::from_millis(5));
    }
    let took = start.elapsed();
    assert!(instance.controller.is_crashed(), "it ends at the limit");
    assert!(
        took > Duration::from_secs(7) && took < Duration::from_secs(25),
        "at the load limit of {limit:?}: {took:?}"
    );
    assert!(
        slowest < Duration::from_secs(1),
        "idle does not wait for the loading plug-in: {slowest:?}"
    );
    drop(editor);
    drop(host);
    drop(instance);
}

/// A request the sandbox handles for longer than Windows' 5 s hang threshold leaves the editor's
/// thread without window messages; that is a slow call, not a hung editor.
#[test]
fn slow_request_with_the_editor_open_is_not_a_hung_editor() {
    let host = HostWindow::new();
    let mut config = SandboxConfig::new(worker());
    config.call_timeout = Duration::from_secs(60);
    let mut instance = sandboxed_with(RESIZABLE, config);
    let editor = instance
        .controller
        .open_editor_scaled(host.parent(), 1.0)
        .unwrap();
    let child = host.child();
    let slow = PluginState {
        format: PluginFormatKind::Clap,
        data: b"sleep 6500".to_vec(),
    };
    instance.controller.load_state(&slow).unwrap();
    assert!(!instance.controller.is_crashed());
    instance.controller.idle();
    assert!(!instance.controller.is_crashed());
    // SAFETY: plain query.
    assert_ne!(unsafe { IsWindow(child) }, 0);
    drop(editor);
    drop(host);
    drop(instance);
}

/// An editor that takes longer to open than a control call may take (a large GPU editor on a
/// loaded machine) opens
/// within the editor open timeout instead of ending the instance.
#[test]
fn a_slow_editor_open_is_not_a_crash() {
    let host = HostWindow::new();
    let mut config = SandboxConfig::new(worker());
    config.call_timeout = Duration::from_secs(2);
    let mut instance = sandboxed_with(RESIZABLE, config);
    let slow = PluginState {
        format: PluginFormatKind::Clap,
        data: b"slowgui 4000".to_vec(),
    };
    instance.controller.load_state(&slow).unwrap();
    let start = Instant::now();
    let editor = instance
        .controller
        .open_editor_scaled(host.parent(), 1.0)
        .expect("a slow editor open succeeds");
    assert!(
        start.elapsed() >= Duration::from_secs(4),
        "{:?}",
        start.elapsed()
    );
    assert!(!instance.controller.is_crashed());
    let report = instance
        .controller
        .last_editor_open()
        .expect("an open report");
    assert_eq!(report.visible_child, Some(true), "{report:?}");
    // Control calls keep their own, shorter timeout and still work.
    instance.controller.idle();
    assert!(!instance.controller.is_crashed());
    drop(editor);
    drop(host);
    drop(instance);
}

#[test]
fn fault_in_the_sandboxed_editor_is_contained() {
    let host = HostWindow::new();
    let mut instance = sandboxed(RESIZABLE);
    let events = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&events);
    instance
        .controller
        .set_host_event_handler(Box::new(move |e| sink.borrow_mut().push(e)));
    let editor = instance
        .controller
        .open_editor_scaled(host.parent(), 1.0)
        .unwrap();
    let child = host.child();
    // Key `X` makes the fixture's window procedure raise an access violation, in the sandbox.
    // SAFETY: posting to a window of another process is allowed.
    unsafe { PostMessageW(child, WM_KEYDOWN, usize::from(b'X'), 0) };
    assert!(eventually(|| {
        instance.controller.idle();
        events
            .borrow()
            .iter()
            .any(|e| matches!(e, HostEvent::Crashed { .. }))
    }));
    // This process, its window and the control channel are fine.
    // SAFETY: plain query.
    assert_ne!(unsafe { IsWindow(host.0) }, 0);
    drop(editor);
    drop(host);
    drop(instance);
}

/// A sandboxed editor is warmed up the same way: built in the sandbox process inside the
/// off-screen window and closed again; the instance stays usable.
#[test]
fn sandboxed_editor_warm_up() {
    use hyperion_plugin_host::warmup::{self, WarmUp};

    let mut instance = sandboxed(RESIZABLE);
    let controller = instance.controller.as_mut();
    assert!(matches!(
        warmup::warm_up(controller).unwrap(),
        WarmUp::Done(_)
    ));
    let events = log(controller);
    let create = events.iter().position(|e| e == "create").unwrap();
    let destroy = events.iter().position(|e| e == "destroy").unwrap();
    assert!(events[create..destroy].iter().any(|e| e == "set_parent"));
    assert!(!controller.is_crashed());

    let host = HostWindow::new();
    let editor = controller.open_editor(host.parent()).unwrap();
    assert_eq!(editor.native_size(), (400, 300));
    drop(editor);
}

/// The same plug-in's editor opened twice, by two instances (sandboxed and in process, two
/// sandboxes): closing one leaves the other open and alive, and each records only its own window.
#[test]
fn two_editors_of_one_plugin_stay_apart() {
    let module = fixture_module();
    let descriptor = ClapFormat::new()
        .scan(&module)
        .unwrap()
        .into_iter()
        .find(|d| d.name == RESIZABLE)
        .unwrap();
    let in_process = || {
        ClapFormat::new()
            .instantiate(
                &descriptor,
                &InstantiateConfig {
                    sample_rate: 48_000.0,
                    max_block_frames: 64,
                    layout: None,
                    all_output_buses: false,
                },
            )
            .unwrap()
    };
    for in_process_first in [true, false] {
        let host_a = HostWindow::new();
        let host_b = HostWindow::new();
        let mut a = if in_process_first {
            in_process()
        } else {
            sandboxed(RESIZABLE)
        };
        let mut b = sandboxed(RESIZABLE);
        let editor_a = a.controller.open_editor(host_a.parent()).unwrap();
        let editor_b = b.controller.open_editor(host_b.parent()).unwrap();
        let (child_a, child_b) = (host_a.child(), host_b.child());
        assert_ne!(child_a, child_b);

        // SAFETY: posting to a window of another process is allowed.
        unsafe { PostMessageW(child_b, WM_KEYDOWN, usize::from(b'B'), 0) };
        assert!(eventually(|| log(b.controller.as_mut())
            .iter()
            .any(|e| e == "key 0x42")));

        drop(editor_a);
        // SAFETY: plain queries.
        assert_eq!(unsafe { IsWindow(child_a) }, 0, "A's editor closed");
        // SAFETY: plain query.
        assert_ne!(unsafe { IsWindow(child_b) }, 0, "B's editor still open");
        let a_log = log(a.controller.as_mut());
        let b_log = log(b.controller.as_mut());
        assert!(a_log.contains(&"destroy".to_owned()));
        assert!(!b_log.contains(&"destroy".to_owned()), "{b_log:?}");
        assert!(!a_log.iter().any(|e| e == "key 0x42"), "{a_log:?}");
        assert!(!b.controller.is_crashed());

        // B still takes input and closes on its own.
        // SAFETY: as above.
        unsafe { PostMessageW(child_b, WM_KEYDOWN, usize::from(b'C'), 0) };
        assert!(eventually(|| log(b.controller.as_mut())
            .iter()
            .any(|e| e == "key 0x43")));
        drop(editor_b);
        // SAFETY: plain query.
        assert_eq!(unsafe { IsWindow(child_b) }, 0);
    }
}

/// A state that makes the fixture's next editor open sleep `ms` before it creates its window.
fn slow_gui(ms: u64) -> PluginState {
    PluginState {
        format: PluginFormatKind::Clap,
        data: format!("slowgui {ms}").into_bytes(),
    }
}

/// Polls `ticket` as the application's frame loop does (pump, idle, poll every 10 ms) until it
/// is no longer pending (20 s at most). Returns the end and the longest single frame's
/// idle + poll time.
fn poll_open(
    controller: &mut dyn PluginController,
    ticket: &mut EditorOpenTicket,
) -> (EditorOpenPoll, Duration) {
    let start = Instant::now();
    let mut longest = Duration::ZERO;
    while start.elapsed() < Duration::from_secs(20) {
        pump();
        let frame = Instant::now();
        controller.idle();
        let poll = controller.poll_editor_open(ticket);
        longest = longest.max(frame.elapsed());
        if !matches!(poll, EditorOpenPoll::Pending) {
            return (poll, longest);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the editor open did not end within 20 s");
}

/// A slow sandboxed editor open does not hold the application's thread: `begin` returns at
/// once, every frame's idle + poll stays short while the plug-in builds its window, and the
/// editor arrives with its report.
#[test]
fn a_background_editor_open_does_not_hold_the_app() {
    let host = HostWindow::new();
    let mut instance = sandboxed(RESIZABLE);
    let controller = instance.controller.as_mut();
    controller.load_state(&slow_gui(2000)).unwrap();
    let start = Instant::now();
    let mut ticket = controller.begin_editor_open(host.parent(), 1.0).unwrap();
    assert!(ticket.is_pending());
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "begin waited {:?}",
        start.elapsed()
    );
    let (poll, longest) = poll_open(controller, &mut ticket);
    let EditorOpenPoll::Ready(editor) = poll else {
        panic!("{poll:?}");
    };
    assert!(
        start.elapsed() >= Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
    assert!(
        longest < Duration::from_millis(200),
        "a frame took {longest:?}"
    );
    assert!(!controller.is_crashed());
    assert_eq!(editor.native_size(), (400, 300));
    assert_ne!(owner_process(host.child()), 0);
    let report = controller.last_editor_open().expect("an open report");
    assert!(report.sandboxed && report.error.is_none(), "{report:?}");
    assert_eq!(report.visible_child, Some(true), "{report:?}");
    assert!(report.total >= Duration::from_secs(2), "{report:?}");
    // The ticket is used up.
    assert!(matches!(
        controller.poll_editor_open(&mut ticket),
        EditorOpenPoll::Failed(_)
    ));
    drop(editor);
    assert!(log(controller).contains(&"destroy".to_owned()));
}

/// An editor open sent behind an idle that a loading plug-in has not answered, after the load
/// window closed: it waits for the load, then has its own time in full.
#[test]
fn an_editor_open_behind_a_loading_idle_waits_for_the_load() {
    let host = HostWindow::new();
    let limit = Duration::from_secs(6);
    let own = Duration::from_millis(2500);
    let mut config = SandboxConfig::new(worker());
    config.editor_open_timeout = own;
    // Under the load limit, so that the idle gets that one.
    config.call_timeout = Duration::from_secs(2);
    config.load_limits = Some(LoadLimits {
        base: limit,
        ceiling: limit,
        ..LoadLimits::default()
    });
    let mut instance = sandboxed_with(RESIZABLE, config);
    let controller = instance.controller.as_mut();
    controller.load_state(&slow_gui(1800)).unwrap();
    // Its main thread is busy for 8.5 s from now on.
    let busy = PluginState {
        format: PluginFormatKind::Clap,
        data: b"busy 8500 0".to_vec(),
    };
    controller.load_state(&busy).unwrap();
    let loaded = Instant::now();
    // The idle sent at 4 s may take until 10 s; the window closes at 6 s.
    std::thread::sleep(Duration::from_secs(4));
    while loaded.elapsed() < Duration::from_millis(6500) {
        pump();
        controller.idle();
        std::thread::sleep(Duration::from_millis(20));
    }
    let start = Instant::now();
    let mut ticket = controller.begin_editor_open(host.parent(), 1.0).unwrap();
    let (poll, longest) = poll_open(controller, &mut ticket);
    let EditorOpenPoll::Ready(editor) = poll else {
        panic!("{poll:?} after {:?}", start.elapsed());
    };
    assert!(start.elapsed() > own, "{:?}", start.elapsed());
    assert!(loaded.elapsed() > Duration::from_secs(10));
    assert!(
        longest < Duration::from_millis(500),
        "a frame took {longest:?}"
    );
    assert!(!controller.is_crashed());
    drop(editor);
    assert!(log(controller).contains(&"destroy".to_owned()));
}

/// A control call made while a background open runs waits for the open (its answer would come
/// after the open's); the open's result is kept for the ticket's next poll.
#[test]
fn a_call_during_a_background_open_waits_for_it() {
    let host = HostWindow::new();
    let mut instance = sandboxed(RESIZABLE);
    let controller = instance.controller.as_mut();
    controller.load_state(&slow_gui(1500)).unwrap();
    let mut ticket = controller.begin_editor_open(host.parent(), 1.0).unwrap();
    // A second open cannot start meanwhile.
    assert!(controller.begin_editor_open(host.parent(), 1.0).is_err());
    let start = Instant::now();
    let record = log(controller);
    assert!(
        start.elapsed() >= Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );
    assert!(record.iter().any(|e| e == "show"), "{record:?}");
    let EditorOpenPoll::Ready(editor) = controller.poll_editor_open(&mut ticket) else {
        panic!("the settled open is handed over at the next poll");
    };
    assert_eq!(editor.native_size(), (400, 300));
    assert!(!controller.is_crashed());
}

/// An open past the editor open time limit ends the sandbox; the poll fails with `Crashed`.
#[test]
fn a_background_open_past_its_time_limit_fails() {
    let host = HostWindow::new();
    let mut config = SandboxConfig::new(worker());
    config.editor_open_timeout = Duration::from_secs(1);
    let mut instance = sandboxed_with(RESIZABLE, config);
    let controller = instance.controller.as_mut();
    controller.load_state(&slow_gui(5000)).unwrap();
    let start = Instant::now();
    let mut ticket = controller.begin_editor_open(host.parent(), 1.0).unwrap();
    let (poll, longest) = poll_open(controller, &mut ticket);
    assert!(
        matches!(
            poll,
            EditorOpenPoll::Failed(hyperion_plugin_host::PluginError::Crashed(_))
        ),
        "{poll:?}"
    );
    assert!(
        start.elapsed() < Duration::from_secs(4),
        "{:?}",
        start.elapsed()
    );
    assert!(
        longest < Duration::from_millis(500),
        "a frame took {longest:?}"
    );
    assert!(controller.is_crashed());
    let report = controller.last_editor_open().expect("an open report");
    assert!(report.error.is_some(), "{report:?}");
    // SAFETY: plain query.
    assert_ne!(unsafe { IsWindow(host.0) }, 0);
}

/// A plug-in whose editor open shows its own dialog (a notice about its library) waits
/// for the user there; the time the dialog is up does not count against the open's time limit,
/// so the open finishes instead of ending the sandbox. The same plug-in without a dialog but as
/// slow is still ended ([`a_background_open_past_its_time_limit_fails`]).
#[test]
fn a_dialog_in_the_editor_open_does_not_count_against_its_time_limit() {
    let host = HostWindow::new();
    let mut config = SandboxConfig::new(worker());
    config.editor_open_timeout = Duration::from_secs(1);
    let mut instance = sandboxed_with(RESIZABLE, config);
    let controller = instance.controller.as_mut();
    controller
        .load_state(&PluginState {
            format: PluginFormatKind::Clap,
            data: b"dialoggui 3000".to_vec(),
        })
        .unwrap();
    let start = Instant::now();
    let mut ticket = controller.begin_editor_open(host.parent(), 1.0).unwrap();
    let (poll, longest) = poll_open(controller, &mut ticket);
    let EditorOpenPoll::Ready(editor) = poll else {
        panic!("the open finishes after the dialog: {poll:?}");
    };
    assert!(
        start.elapsed() >= Duration::from_secs(3),
        "{:?}",
        start.elapsed()
    );
    assert!(
        longest < Duration::from_millis(500),
        "a frame took {longest:?}"
    );
    assert!(!controller.is_crashed());
    assert_eq!(editor.native_size(), (400, 300));
    drop(editor);
    drop(host);
}

/// Closing the editor's window while it opens: the open finishes in the background, its editor
/// is closed again, the poll says `Cancelled`, and the instance opens its editor again.
#[test]
fn a_cancelled_background_open_closes_cleanly() {
    let host = HostWindow::new();
    let mut instance = sandboxed(RESIZABLE);
    let controller = instance.controller.as_mut();
    controller.load_state(&slow_gui(1500)).unwrap();
    let mut ticket = controller.begin_editor_open(host.parent(), 1.0).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    pump();
    controller.cancel_editor_open(&mut ticket);
    // The parent stays until the poll lets go of it.
    assert!(matches!(
        controller.poll_editor_open(&mut ticket),
        EditorOpenPoll::Pending
    ));
    let (poll, longest) = poll_open(controller, &mut ticket);
    assert!(matches!(poll, EditorOpenPoll::Cancelled), "{poll:?}");
    assert!(
        longest < Duration::from_millis(500),
        "a frame took {longest:?}"
    );
    assert!(!controller.is_crashed());
    let record = log(controller);
    assert!(record.contains(&"destroy".to_owned()), "{record:?}");
    // SAFETY: plain query on our window.
    let child = unsafe { GetWindow(host.0, GW_CHILD) };
    assert!(child.is_null(), "no editor window left");
    // It opens again.
    let mut ticket = controller.begin_editor_open(host.parent(), 1.0).unwrap();
    let (poll, _) = poll_open(controller, &mut ticket);
    assert!(matches!(poll, EditorOpenPoll::Ready(_)), "{poll:?}");
}

/// The sandbox dies while its editor opens: `is_crashed` turns true and the poll fails with
/// `Crashed`, long before the open time limit.
#[test]
fn a_plugin_dying_during_a_background_open_fails_the_poll() {
    let host = HostWindow::new();
    let mut instance = sandboxed(RESIZABLE);
    let controller = instance.controller.as_mut();
    controller.load_state(&slow_gui(10_000)).unwrap();
    let start = Instant::now();
    let mut ticket = controller.begin_editor_open(host.parent(), 1.0).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    controller.poison();
    let (poll, _) = poll_open(controller, &mut ticket);
    assert!(
        matches!(
            poll,
            EditorOpenPoll::Failed(hyperion_plugin_host::PluginError::Crashed(_))
        ),
        "{poll:?}"
    );
    assert!(controller.is_crashed());
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
}
